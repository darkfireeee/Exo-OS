//! A thread that waits, and the race with whoever wakes it.

use super::super::preempt::MAX_CPUS;
use super::super::task::{CpuId, TaskState, ThreadControlBlock};
use super::context_switch;
use super::current::current_thread_raw;

/// Blocks current thread.
///
/// To be called AFTER inserting thread into a wait queue (futex bucket,
/// IpcWaitQueue, etc.) to guarantee a wakeup is not missed.
///
/// The thread resumes from this call after `wake_enqueue()` is called
/// on its TCB by the waking entity.
///
/// # Safety
/// - Preemption must be disabled or caller must guarantee that a wakeup
///   cannot arrive between queue insertion and this call.
/// - Thread must have a wakeup mechanism in place (waiter.woken, etc.).
pub unsafe fn block_current_thread() {
    debug_assert!(
        crate::scheduler::core::preempt::PreemptGuard::depth() == 0,
        "block_current_thread: appelé avec PreemptGuard actif"
    );

    let tcb_ptr = current_thread_raw();
    if tcb_ptr.is_null() {
        // Scheduler not yet initialized — short spin.
        for _ in 0..1_000 {
            core::hint::spin_loop();
        }
        return;
    }

    let tcb = &mut *tcb_ptr;
    let cpu_id = tcb.current_cpu();
    if (cpu_id.0 as usize) < MAX_CPUS {
        match tcb.state() {
            TaskState::Runnable => {
                // SAFETY: tcb comes from current_thread_raw() and cpu_id is valid.
                unsafe {
                    finish_preblock_wake(cpu_id, tcb);
                }
                return;
            }
            TaskState::Running => return,
            TaskState::Sleeping
            | TaskState::Uninterruptible
            | TaskState::Stopped
            | TaskState::Dead => {}
            state => {
                debug_assert!(
                    false,
                    "block_current_thread: état inattendu {:?}; l'appelant doit transitionner le thread avant blocage",
                    state
                );
                return;
            }
        }
        schedule_block(cpu_id, tcb);
        // Thread resumes here after wake_enqueue() is called.
    }
}
// ─────────────────────────────────────────────────────────────────────────────
// schedule_block — blocking current thread (without re-enqueuing)
// ─────────────────────────────────────────────────────────────────────────────

/// Completes a wakeup race that arrived before actual blocking.
///
/// Sleep/wait protocol is two-phase: caller first publishes thread as
/// `Sleeping`, then calls `schedule_block()`. A timer or waker can legally
/// perform `Sleeping -> Runnable` and enqueue it between these two operations.
/// Since thread is still running on this CPU, the runqueue entry must be removed
/// and state returned to `Running` instead of blocking.
///
/// # Safety
/// `current` must be current TCB of `cpu_id`.
pub unsafe fn finish_preblock_wake(
    cpu_id: CpuId,
    current: &mut ThreadControlBlock,
) {
    use core::ptr::NonNull;

    let current_ptr = NonNull::new_unchecked(current as *mut ThreadControlBlock);
    if (cpu_id.0 as usize) >= MAX_CPUS {
        current.set_state(TaskState::Running);
        return;
    }
    let mut rq = crate::scheduler::core::runqueue::run_queue(cpu_id);
    let _ = rq.remove(current_ptr);
    current.set_state(TaskState::Running);
    rq.current = Some(current_ptr);
}

/// Blocks current thread without re-enqueuing into run queue.
///
/// To be called after inserting thread into a WaitQueue and
/// setting its state to `Sleeping` or `Uninterruptible`.
/// Thread will only be rescheduled when a call to `wake_one`/`wake_all`
/// transitions state to `Runnable` AND re-enqueues it into RQ.
///
/// # Safety
/// - Must execute in the context of `current` on `cpu_id`, without already
///   holding `run_queue(cpu_id)`.
/// - `current` must already have state set to Sleeping/Uninterruptible/Stopped/Dead.
///   Do NOT call if intending to preserve Running or Runnable state.
pub unsafe fn schedule_block(
    cpu_id: CpuId,
    current: &mut ThreadControlBlock,
) {
    use crate::scheduler::core::pick_next::{pick_next_task, PickResult};
    use crate::scheduler::core::preempt::IrqGuard;
    use core::ptr::NonNull;

    if (cpu_id.0 as usize) >= MAX_CPUS {
        return;
    }

    let current_ptr = NonNull::new_unchecked(current as *mut ThreadControlBlock);
    let selected = {
        let mut rq = crate::scheduler::core::runqueue::run_queue(cpu_id);
        match current.state() {
            TaskState::Runnable => {
                let _ = rq.remove(current_ptr);
                current.set_state(TaskState::Running);
                rq.current = Some(current_ptr);
                return;
            }
            TaskState::Running => {
                rq.current = Some(current_ptr);
                return;
            }
            TaskState::Sleeping
            | TaskState::Uninterruptible
            | TaskState::Stopped
            | TaskState::Dead => {}
            _ => return,
        }

        let mut idle_thread = match rq.idle_thread {
            Some(idle) => Some(idle),
            None => {
                let recovered = crate::scheduler::core::boot_idle::published_boot_idle(rq.cpu.0);
                if let Some(idle) = recovered {
                    rq.set_idle_thread(idle);
                    if rq.current.is_none() {
                        rq.current = Some(idle);
                    }
                }
                recovered
            }
        };

        if idle_thread.is_none() {
            for _ in 0..1024 {
                if let Some(idle) = crate::scheduler::core::boot_idle::published_boot_idle(rq.cpu.0)
                {
                    rq.set_idle_thread(idle);
                    if rq.current.is_none() {
                        rq.current = Some(idle);
                    }
                    idle_thread = Some(idle);
                    break;
                }
                core::hint::spin_loop();
            }
        }

        if current.is_queued() {
            let _ = rq.remove(current_ptr);
            current.clear_queued();
        }
        let next_candidate = match pick_next_task(&mut rq, Some(current_ptr)) {
            PickResult::Switch(next) if !core::ptr::eq(current, next.as_ptr()) => Some(next),
            PickResult::Switch(_) | PickResult::KeepRunning | PickResult::GoIdle => {
                idle_thread.filter(|idle| !core::ptr::eq(current, idle.as_ptr()))
            }
        };

        let Some(next) = next_candidate else {
            current.set_state(TaskState::Running);
            rq.current = Some(current_ptr);
            return;
        };

        // Re-check under the run-queue lock in case a concurrent waker
        // transitioned `current` back to Runnable before lock acquisition.
        if !matches!(
            current.state(),
            TaskState::Sleeping
                | TaskState::Uninterruptible
                | TaskState::Stopped
                | TaskState::Dead
        ) {
            let next_ref = &*next.as_ptr();
            if !next_ref.is_idle() && next_ref.state() == TaskState::Runnable {
                let _ = rq.enqueue(next);
            }
            let _ = rq.remove(current_ptr);
            current.set_state(TaskState::Running);
            rq.current = Some(current_ptr);
            return;
        }

        rq.current = Some(next);
        let flags = rq.unlock_keep_irqs();
        Some((next, flags))
    };

    let Some((next, irq_flags)) = selected else {
        return;
    };

    // SAFETY: next comes from run queue or published idle TCB for this CPU.
    context_switch(current, &mut *next.as_ptr());
    // SAFETY: restores IF flag captured on entry to critical section;
    // irq_flags is locally saved RFLAGS, Ring 0.
    unsafe {
        IrqGuard::restore_irq_flags(irq_flags);
    }
}
