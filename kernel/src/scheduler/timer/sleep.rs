// kernel/src/scheduler/timer/sleep.rs
//
// Blocking sleeps backed by the per-CPU hrtimer wheel.

use crate::scheduler::core::runqueue::run_queue;
use crate::scheduler::core::switch::{
    block_current_thread, current_thread_raw, finish_preblock_wake,
};
use crate::scheduler::core::task::{CpuId, TaskState, ThreadControlBlock};
use crate::scheduler::timer::{clock::monotonic_ns, hrtimer};
use core::ptr::NonNull;
use core::sync::atomic::Ordering;

/// Cancels the sleep timer of this thread, if it has one.
///
/// Called upon return from a sleep woken other than by its timer and from
/// `do_exit()` before reaper can observe the thread as dead.
pub fn cancel_sleep_timer_for_tcb(tcb: &ThreadControlBlock) {
    hrtimer::cancel(tcb);
}

/// Makes a sleeping thread ready, and tells its processor: one that sleeps (`hlt`) would otherwise see the thread
/// at its next tick only. Every wake-up has to end here. Its sleep timer, if any, is cancelled when it runs.
///
/// # Safety
/// The thread is alive, and no run queue is locked.
pub unsafe fn wake_thread(tcb_nn: NonNull<ThreadControlBlock>) {
    let _waking = Waking::start();
    // SAFETY: contract of this function.
    unsafe { wake_anywhere(tcb_nn) };
}

/// # Safety
/// That of [`wake_thread`], with [`Waking`].
unsafe fn wake_anywhere(tcb_nn: NonNull<ThreadControlBlock>) {
    // SAFETY: contract of this function.
    unsafe {
        crate::scheduler::smp::placement::wake(tcb_nn);
        wake_where_it_is(tcb_nn);
    }
}

/// Several processors that share the kernel may wake threads, even the same one: one after the other. Nothing else moves
/// a thread meanwhile, as the rest of the scheduler is alone in the kernel.
struct Waking {
    _lock: spin::MutexGuard<'static, ()>,
    _interrupts_off: crate::scheduler::core::preempt::IrqGuard,
}

impl Waking {
    fn start() -> Self {
        static LOCK: spin::Mutex<()> = spin::Mutex::new(());
        // First: a handler that wakes somebody would wait for ever.
        let interrupts_off = crate::scheduler::core::preempt::IrqGuard::new();
        Self { _lock: LOCK.lock(), _interrupts_off: interrupts_off }
    }
}

/// Wakes a server for the program that runs here and is about to sleep until its answer, on this processor if nobody
/// else waits for it.
///
/// # Safety
/// That of [`wake_thread`] and of `placement::bring_here`.
pub unsafe fn wake_server_here(tcb_nn: NonNull<ThreadControlBlock>) {
    let _waking = Waking::start();
    // SAFETY: contract of this function.
    unsafe {
        if crate::scheduler::smp::placement::bring_here(tcb_nn) {
            wake_where_it_is(tcb_nn);
        } else {
            wake_anywhere(tcb_nn);
        }
    }
}

/// On the processor that the thread has.
///
/// # Safety
/// That of [`wake_thread`], with [`Waking`].
unsafe fn wake_where_it_is(tcb_nn: NonNull<ThreadControlBlock>) {
    // SAFETY: contract of this function.
    let tcb_ref = unsafe { tcb_nn.as_ref() };
    if tcb_ref.is_exiting() {
        return;
    }
    let cpu_raw = tcb_ref.cpu_id.load(Ordering::Relaxed) as usize;
    if cpu_raw >= crate::scheduler::core::preempt::MAX_CPUS {
        return;
    }
    let transitioned = tcb_ref.try_transition(TaskState::Sleeping, TaskState::Runnable);
    if transitioned || (tcb_ref.state() == TaskState::Runnable && !tcb_ref.is_queued()) {
        // SAFETY: a processor of the scheduler, whose queue nobody here has locked.
        unsafe {
            run_queue(CpuId(cpu_raw as u32)).enqueue_woken(tcb_nn);
            if crate::scheduler::smp::placement::takes_over(tcb_ref, cpu_raw) {
                crate::scheduler::core::switch::notify_cpu_reschedule(cpu_raw);
            }
        }
    }
}

/// After a fault of the kernel, that may have stopped somebody who was about to wake a thread: those that sleep until a time have
/// their timer again, and the others look again at what they wait for, as after a signal.
///
/// # Safety
/// The processor is alone in the kernel, without any lock. `all_threads` gives each thread that is alive, once.
pub unsafe fn all_look_again(nr_cpus: usize, all_threads: impl Fn(&mut dyn FnMut(NonNull<ThreadControlBlock>))) {
    hrtimer::make_again(nr_cpus, &all_threads);
    all_threads(&mut |thread| {
        // SAFETY: caller's contract.
        let tcb = unsafe { thread.as_ref() };
        if tcb.state() == TaskState::Sleeping && tcb.sleep_until().load(Ordering::Acquire) == 0 {
            // SAFETY: as above.
            unsafe { wake_thread(thread) };
        }
    });
}

/// Whether a thread sleeps long after its time: its timer is lost.
pub fn is_somebody_late(all_threads: impl Fn(&mut dyn FnMut(NonNull<ThreadControlBlock>))) -> bool {
    /// The processor of its timer may be busy, or stopped with its virtual machine.
    const LATE_NS: u64 = 300_000_000;
    let (now, mut is_late) = (monotonic_ns(), false);
    all_threads(&mut |thread| {
        // SAFETY: those that are given are alive.
        let tcb = unsafe { thread.as_ref() };
        let until = tcb.sleep_until().load(Ordering::Acquire);
        is_late |= until != 0 && until.saturating_add(LATE_NS) < now && tcb.state() == TaskState::Sleeping;
    });
    is_late
}

/// Sleep until `target_ns` in the scheduler monotonic clock.
///
/// Returns `false` when the current thread is interrupted by a pending signal or
/// when the scheduler is not ready enough to block this caller.
pub fn sleep_until_ns(target_ns: u64) -> bool {
    sleep_until_ns_if(target_ns, || true)
}

/// Sleeps until `target_ns` only if `should_sleep()` remains `true` AFTER transitioning
/// to `Sleeping` and arming the wakeup timer (closes lost-wakeup races).
pub fn sleep_until_ns_if<F: FnOnce() -> bool>(target_ns: u64, should_sleep: F) -> bool {
    let now = monotonic_ns();
    if now >= target_ns {
        return true;
    }

    let tcb = current_thread_raw();
    if tcb.is_null() {
        return false;
    }

    unsafe {
        let tcb_ref = &mut *tcb;
        let cpu_raw = tcb_ref.cpu_id.load(Ordering::Relaxed) as usize;
        if cpu_raw >= crate::scheduler::core::preempt::MAX_CPUS {
            return false;
        }

        tcb_ref.set_state(TaskState::Sleeping);
        if !hrtimer::arm(cpu_raw, target_ns, NonNull::new_unchecked(tcb)) {
            tcb_ref.set_state(TaskState::Running);
            return false;
        }

        core::sync::atomic::fence(Ordering::SeqCst);
        if !should_sleep() {
            hrtimer::cancel(tcb_ref);
            if tcb_ref.state() == TaskState::Runnable {
                finish_preblock_wake(CpuId(cpu_raw as u32), tcb_ref);
            } else {
                let _ = tcb_ref.try_transition(TaskState::Sleeping, TaskState::Running);
            }
            return !tcb_ref.has_signal_pending();
        }

        block_current_thread();
        if tcb_ref.state() == TaskState::Runnable {
            finish_preblock_wake(CpuId(cpu_raw as u32), tcb_ref);
        }
        cancel_sleep_timer_for_tcb(tcb_ref);
        !tcb_ref.has_signal_pending()
    }
}

/// Same thing for a program that asks to sleep: a signal that came just before ends it as well as one that comes meanwhile.
/// Otherwise, a program that is killed at that moment only dies at the end of its sleep.
///
/// The kernel itself may have to sleep whatever the signals are: it uses the others.
pub fn sleep_until_ns_or_signal(target_ns: u64) -> bool {
    sleep_until_ns_if(target_ns, || !is_interrupted())
}

/// Whether the current thread has a signal to look at.
pub fn is_interrupted() -> bool {
    let tcb = current_thread_raw();
    // SAFETY: the thread that runs here, if there is one.
    !tcb.is_null() && unsafe { &*tcb }.has_signal_pending()
}

/// Sleep for a relative duration in nanoseconds only while `should_sleep()` returns `true`.
#[inline]
pub fn sleep_ns_if<F: FnOnce() -> bool>(duration_ns: u64, should_sleep: F) -> bool {
    sleep_until_ns_if(monotonic_ns().saturating_add(duration_ns), should_sleep)
}

/// Sleep for a relative duration in nanoseconds.
#[inline]
pub fn sleep_ns(duration_ns: u64) -> bool {
    sleep_until_ns(monotonic_ns().saturating_add(duration_ns))
}

/// Wakes a thread previously put to sleep via `sleep_until_ns_if` (or `block_current_thread`),
/// cancelling any pending sleep timer first. Safe to call from any thread context.
pub fn wake_sleeping_tcb(tcb_raw: u64) {
    futex_wake_hook(tcb_raw, 0);
}

fn futex_tid_hook() -> u64 {
    current_thread_raw() as u64
}

fn futex_wake_hook(tcb_raw: u64, _wake_code: i32) {
    core::sync::atomic::fence(Ordering::SeqCst);
    if tcb_raw == 0 {
        return;
    }
    let tcb = tcb_raw as *mut ThreadControlBlock;
    let Some(tcb_nn) = NonNull::new(tcb) else {
        return;
    };
    // SAFETY: tcb_nn points to a valid ThreadControlBlock of a waiting thread.
    unsafe {
        let _waking = Waking::start();
        cancel_sleep_timer_for_tcb(tcb_nn.as_ref());
        wake_anywhere(tcb_nn);
    }
}

fn futex_sleep_hook(
    waiter: *mut crate::memory::utils::futex_table::FutexWaiter,
    timeout_ns: u64,
) -> i32 {
    if waiter.is_null() {
        return -4;
    }
    // SAFETY: waiter is allocated on the calling thread's stack in sys_futex.
    if unsafe { (*waiter).woken.load(Ordering::Acquire) } {
        return 0;
    }

    let tcb = current_thread_raw();
    if tcb.is_null() {
        return -4;
    }

    let deadline_ns = if timeout_ns > 0 {
        Some(monotonic_ns().saturating_add(timeout_ns))
    } else {
        None
    };

    // SAFETY: tcb is the currently executing thread on this CPU; waiter is valid on stack.
    unsafe {
        let tcb_ref = &mut *tcb;
        while !(*waiter).woken.load(Ordering::Acquire) {
            if tcb_ref.has_signal_pending() {
                return if (*waiter).woken.load(Ordering::Acquire) {
                    0
                } else {
                    -4
                };
            }

            let now = monotonic_ns();
            if let Some(dl) = deadline_ns {
                if now >= dl {
                    return if (*waiter).woken.load(Ordering::Acquire) {
                        0
                    } else {
                        -110
                    };
                }
            }

            let cpu_raw = tcb_ref.cpu_id.load(Ordering::Relaxed) as usize;
            if cpu_raw >= crate::scheduler::core::preempt::MAX_CPUS {
                return -4;
            }

            let step_ns = match deadline_ns {
                Some(dl) => dl.saturating_sub(now).clamp(1, 1_000_000_000),
                None => 10_000_000,
            };

            tcb_ref.set_state(TaskState::Sleeping);
            core::sync::atomic::fence(Ordering::SeqCst);
            let armed = hrtimer::arm(cpu_raw, now.saturating_add(step_ns), NonNull::new_unchecked(tcb));

            if !armed || (*waiter).woken.load(Ordering::Acquire) {
                hrtimer::cancel(tcb_ref);
                if tcb_ref.state() == TaskState::Runnable {
                    finish_preblock_wake(CpuId(cpu_raw as u32), tcb_ref);
                } else {
                    tcb_ref.set_state(TaskState::Running);
                }
                crate::scheduler::core::switch::cooperative_reschedule();
                continue;
            }

            block_current_thread();
            if tcb_ref.state() == TaskState::Runnable {
                finish_preblock_wake(CpuId(cpu_raw as u32), tcb_ref);
            }
            cancel_sleep_timer_for_tcb(tcb_ref);
        }
    }
    0
}

/// Registers the scheduler sleep/wake callbacks into the global futex table.
pub fn init_futex_hooks() {
    crate::memory::utils::futex_table::register_tid_hook(futex_tid_hook);
    crate::memory::utils::futex_table::register_wake_hook(futex_wake_hook);
    crate::memory::utils::futex_table::register_sleep_hook(futex_sleep_hook);
}
