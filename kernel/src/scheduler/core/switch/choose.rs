//! When a processor changes thread: at the end of a turn, when asked, when idle.

use super::super::preempt::MAX_CPUS;
use super::super::task::{CpuId, TaskState, ThreadControlBlock};
use core::sync::atomic::Ordering;
use super::{context_switch, idle_sched_trace};
use super::current::{account_running_vruntime, current_thread_raw};

// ─────────────────────────────────────────────────────────────────────────────
// Voluntary yield
// ─────────────────────────────────────────────────────────────────────────────

/// Voluntary yield of current thread.
/// Places current thread at end of CFS queue before calling context_switch.
///
/// Called from: sys_sched_yield(), mutex_lock() (contention), condvar_wait().
///
/// # Safety
/// `rq` and `current` must be valid, executed in context of current thread.
pub unsafe fn schedule_yield(
    cpu_id: CpuId,
    current: &mut ThreadControlBlock,
) -> bool {
    use crate::scheduler::core::pick_next::{pick_next_task, PickResult};
    use crate::scheduler::core::preempt::IrqGuard;
    use core::ptr::NonNull;

    if (cpu_id.0 as usize) >= MAX_CPUS {
        return false;
    }

    let ptr = NonNull::new_unchecked(current as *mut ThreadControlBlock);
    let selected = {
        let mut rq = crate::scheduler::core::runqueue::run_queue(cpu_id);

        if current.state() != TaskState::Running {
            return false;
        }

        // Re-enqueue current BEFORE picking next (CFS round-robin).
        // Charge elapsed CPU time first so current's vruntime reflects its run
        // and cannot starve newly woken IPC/IRQ threads across yields.
        account_running_vruntime(cpu_id.0 as usize, current);
        // SAFETY: current is a valid mutable reference, non-null by construction.
        if current.is_queued() {
            let _ = rq.remove(ptr);
            current.clear_queued();
        }
        current.set_state(TaskState::Runnable);
        if !rq.enqueue(ptr) {
            current.set_state(TaskState::Running);
            rq.current = Some(ptr);
            return false;
        }

        let next_pick = match pick_next_task(&mut rq, None) {
            PickResult::Switch(next) if next != ptr => Some(next),
            PickResult::Switch(_) => {
                // Current was chosen and dequeued. If another thread is ready,
                // pick it and re-enqueue current behind it; otherwise yield is a no-op.
                let replacement = if rq.nr_running_usize() > 0 {
                    match pick_next_task(&mut rq, None) {
                        PickResult::Switch(next) if next != ptr => Some(next),
                        _ => None,
                    }
                } else {
                    None
                };

                if let Some(next) = replacement {
                    if rq.enqueue(ptr) {
                        Some(next)
                    } else {
                        current.set_state(TaskState::Running);
                        let _ = rq.enqueue(next);
                        rq.current = Some(ptr);
                        None
                    }
                } else {
                    current.set_state(TaskState::Running);
                    rq.current = Some(ptr);
                    None
                }
            }
            PickResult::KeepRunning | PickResult::GoIdle => {
                let _ = rq.remove(ptr);
                current.set_state(TaskState::Running);
                rq.current = Some(ptr);
                None
            }
        };

        if let Some(next) = next_pick {
            rq.current = Some(next);
            let flags = rq.unlock_keep_irqs();
            Some((next, flags))
        } else {
            None
        }
    };

    let Some((next, irq_flags)) = selected else {
        return false;
    };

    // SAFETY: next comes from run queue, always valid and distinct from current.
    let next_ref = &mut *next.as_ptr();
    context_switch(current, next_ref);
    // SAFETY: restores IF flag captured on entry to critical section;
    // irq_flags is locally saved RFLAGS, Ring 0.
    unsafe {
        IrqGuard::restore_irq_flags(irq_flags);
    }
    true
}

unsafe fn schedule_current(force: bool) -> bool {
    let tcb_ptr = current_thread_raw();
    if tcb_ptr.is_null() {
        return false;
    }

    let current = &mut *tcb_ptr;
    if current.state() != TaskState::Running {
        return false;
    }
    let cpu_id = current.current_cpu();
    if (cpu_id.0 as usize) >= MAX_CPUS {
        return false;
    }

    let should_schedule = if force {
        // A cooperative yield is an explicit selection request. Do not
        // condition it on nr_running: this counter may be transiently
        // behind the CFS/RT structure during fork/IPC paths.
        true
    } else {
        current.need_resched()
    };
    if !should_schedule {
        return false;
    }

    let _ = current.take_need_resched();
    if !force && !current.allowed_on(cpu_id) {
        crate::scheduler::smp::placement::leave_forbidden_processor(current);
        return true;
    }
    schedule_yield(cpu_id, current)
}

/// Honors `NEED_RESCHED` set by tick timer or IPI before returning
/// to userspace.
///
/// Helper is intentionally small: only triggers a switch if current TCB
/// explicitly requests preemption.
///
/// # Safety
/// CPL 0, interrupt context or system call exit.
pub unsafe fn schedule_current_if_needed() -> bool {
    schedule_current(false)
}

/// Cooperative rescheduling point for syscalls spinning in short loops
/// while true sleep queues are not yet wired.
///
/// # Safety
/// CPL 0, called outside non-preemptible critical sections.
pub unsafe fn cooperative_reschedule() -> bool {
    let switched = schedule_current(true);
    #[cfg(target_arch = "x86_64")]
    crate::arch::x86_64::smp::kernel_lock::let_others_in();
    switched
}

/// Cooperatively yields CPU from interruptible Ring 0 kthread code when a
/// higher-priority or waiting task requested preemption (`need_resched()`).
///
/// Safe no-op in tests, under `PreemptGuard`, or inside `IF = 0` syscalls.
#[inline]
pub fn maybe_yield_kthread() {
    #[cfg(all(target_arch = "x86_64", not(test)))]
    {
        if crate::scheduler::core::preempt::PreemptGuard::depth() == 0
            && (crate::arch::x86_64::read_rflags() & (1 << 9)) != 0
        {
            let tcb_ptr = current_thread_raw();
            if !tcb_ptr.is_null() {
                // SAFETY: `tcb_ptr` is the currently executing thread on this CPU.
                let need = unsafe { (*tcb_ptr).need_resched() };
                if need {
                    // SAFETY: `PreemptGuard::depth() == 0` and `IF == 1`.
                    unsafe {
                        let _ = cooperative_reschedule();
                    }
                }
            }
        }
    }
}

/// Lets interrupts in for an instant, 20 times per second, during a long piece of work done
/// by a system call.
///
/// A system call runs with interrupts off from start to end. Without this, saving hundreds
/// of megabytes stops the clock, and the stall watch of ExoPhoenix halts the machine after
/// 10 s. No other task runs here: the timer can only ask for a switch, which is done on the
/// way back to user mode.
///
/// `harmless_locks` counts the locks of the caller that no interrupt handler takes. Nothing
/// happens if it has any other one, since a handler could wait for it forever.
#[inline]
pub fn let_interrupts_in(harmless_locks: u32) {
    #[cfg(all(target_arch = "x86_64", not(test)))]
    {
        use crate::scheduler::sync::held;
        use core::sync::atomic::AtomicU64;
        // The heartbeat moves every 20 ticks, and each window lets one tick in.
        const PERIOD_NS: u64 = 50_000_000;
        static LAST_NS: AtomicU64 = AtomicU64::new(0);

        let interrupts_on = (crate::arch::x86_64::read_rflags() & (1 << 9)) != 0;
        if interrupts_on
            // The handlers expect to be alone.
            || crate::arch::x86_64::smp::kernel_lock::shares_now()
            || crate::scheduler::core::preempt::PreemptGuard::depth() != 0
            || !held::tracking_enabled()
        {
            return;
        }
        let tcb = current_thread_raw();
        // SAFETY: a non-null `current_thread_raw` is the live TCB of the running task.
        if tcb.is_null() || unsafe { (*tcb).held_locks() } != harmless_locks {
            return;
        }
        let now = crate::scheduler::timer::clock::monotonic_ns();
        if now.saturating_sub(LAST_NS.load(Ordering::Relaxed)) < PERIOD_NS {
            return;
        }
        LAST_NS.store(now, Ordering::Relaxed);
        // SAFETY: Ring 0 with the IDT in place, on the stack of the task; the checks above
        // show that no lock shared with an interrupt handler is held.
        unsafe { crate::arch::x86_64::interrupt_window() };
    }
    #[cfg(not(all(target_arch = "x86_64", not(test))))]
    let _ = harmless_locks;
}

/// A scheduling attempt from current CPU's boot idle thread.
///
/// `kernel_main` arrives here on BSP boot stack, with idle TCB already
/// published as `current_tcb`. End of boot must not do `cli; hlt`,
/// otherwise already enqueued kthreads and future user processes
/// can never acquire the CPU. This helper picks a runnable thread, releases
/// preempt section before switch, then transitions from current idle TCB.
///
/// Returns `true` if context switch was attempted.
///
/// # Safety
/// Scheduler and CPU run queue must be initialized, and current TCB
/// must be the published idle TCB for this CPU or a valid kernel TCB.
pub unsafe fn schedule_idle_cpu_once(cpu_id: CpuId) -> bool {
    use crate::scheduler::core::pick_next::{pick_next_task, PickResult};
    use crate::scheduler::core::preempt::IrqGuard;
    use crate::scheduler::core::runqueue::run_queue;
    use core::ptr::NonNull;

    if (cpu_id.0 as usize) >= MAX_CPUS {
        return false;
    }

    let current_ptr = current_thread_raw();
    let Some(current_nn) = NonNull::new(current_ptr) else {
        idle_sched_trace(b"idle_sched: no current\n");
        return false;
    };
    idle_sched_trace(b"idle_sched: enter\n");

    let selected = {
        let mut rq = run_queue(cpu_id);
        let current = &mut *current_nn.as_ptr();

        if rq.nr_running_usize() == 0 && !current.need_resched() {
            idle_sched_trace(b"idle_sched: empty\n");
            None
        } else {
            let _ = current.take_need_resched();
            match pick_next_task(&mut rq, Some(current_nn)) {
                PickResult::Switch(next) if next != current_nn => {
                    idle_sched_trace(b"idle_sched: picked\n");
                    rq.current = Some(next);
                    let flags = rq.unlock_keep_irqs();
                    Some((next, flags))
                }
                PickResult::Switch(_) | PickResult::KeepRunning | PickResult::GoIdle => {
                    idle_sched_trace(b"idle_sched: no next\n");
                    None
                }
            }
        }
    };

    let Some((next, irq_flags)) = selected else {
        return false;
    };

    let current = &mut *current_nn.as_ptr();
    idle_sched_trace(b"idle_sched: switch\n");
    context_switch(current, &mut *next.as_ptr());
    // SAFETY: restores IF flag captured on entry to critical section;
    // irq_flags is locally saved RFLAGS, Ring 0.
    unsafe {
        IrqGuard::restore_irq_flags(irq_flags);
    }
    true
}
