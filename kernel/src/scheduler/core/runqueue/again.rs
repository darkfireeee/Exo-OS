//! The queues of all processors, made again from the threads themselves, after a fault that may have come in the middle of a
//! change (`exophoenix/recovery.rs`).

use super::super::task::{CpuId, TaskState, ThreadControlBlock};
use super::access::{run_queue, RUNQUEUE_NR_CPUS};
use core::ptr::NonNull;
use core::sync::atomic::Ordering;

/// Whether this thread waits for a processor. One that has never run, and that is in no queue, was not started yet.
fn waits(thread: &ThreadControlBlock) -> bool {
    thread.state() == TaskState::Runnable && !thread.is_idle() && (thread.is_queued() || thread.switch_count != 0)
}

/// Empties all queues, and puts back each thread that waits for a processor. `all_threads` gives each of them once.
///
/// # Safety
/// The processor is alone in the kernel, and has no lock.
pub unsafe fn make_again(all_threads: impl Fn(&mut dyn FnMut(NonNull<ThreadControlBlock>))) {
    let count = RUNQUEUE_NR_CPUS.load(Ordering::Acquire);
    for cpu in 0..count {
        // SAFETY: the queues are there since the start.
        unsafe { run_queue(CpuId(cpu)) }.empty();
    }
    all_threads(&mut |thread| {
        // SAFETY: contract of this function: all that are given are alive.
        let tcb = unsafe { thread.as_ref() };
        let is_waiting = waits(tcb);
        tcb.clear_queued();
        if is_waiting {
            let cpu = tcb.current_cpu();
            let cpu = if cpu.0 < count { cpu } else { CpuId(0) };
            // SAFETY: as above.
            unsafe { run_queue(cpu) }.enqueue(thread);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scheduler::core::task::test_thread;

    #[test]
    fn who_waits_is_known_from_the_thread() {
        let mut thread = test_thread();
        thread.set_state(TaskState::Runnable);
        assert!(!waits(&thread), "it is being made");
        assert!(thread.try_mark_queued());
        assert!(waits(&thread), "it waits for its first turn");
        thread.clear_queued();
        thread.switch_count = 3;
        assert!(waits(&thread), "a queue has lost it");
        for state in [TaskState::Running, TaskState::Sleeping, TaskState::Dead, TaskState::Stopped] {
            thread.set_state(state);
            assert!(!waits(&thread), "{state:?}");
        }
    }
}
