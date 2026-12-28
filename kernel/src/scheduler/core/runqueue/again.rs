//! The queues of all processors, made again from the threads themselves, after a fault that may have come in the middle of a
//! change (`exophoenix/recovery.rs`).

use super::super::task::{CpuId, TaskState, ThreadControlBlock};
use super::access::{run_queue, RUNQUEUE_NR_CPUS};
use core::ptr::NonNull;
use core::sync::atomic::{AtomicU64, Ordering};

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

/// Threads that wait, as an idle processor has seen them the last time.
static SEEN: AtomicU64 = AtomicU64::new(0);

/// For the processor `here`, that has nothing to do: threads that wait for one, could have this one, and are exactly as they
/// were the last time, are in no queue any more. Whatever has lost them, they are put back. Returns whether it was so.
///
/// # Safety
/// As for [`make_again`].
pub unsafe fn find_the_lost(here: CpuId, all_threads: impl Fn(&mut dyn FnMut(NonNull<ThreadControlBlock>))) -> bool {
    let mut now = 0u64;
    all_threads(&mut |thread| {
        // SAFETY: contract of this function: all that are given are alive.
        let tcb = unsafe { thread.as_ref() };
        if waits(tcb) && tcb.allowed_on(here) {
            now = sum_of(now, thread.as_ptr() as u64, tcb.switch_count);
        }
    });
    let is_lost = SEEN.swap(now, Ordering::Relaxed) == now && now != 0;
    if is_lost {
        // SAFETY: caller's contract.
        unsafe { make_again(all_threads) };
    }
    is_lost
}

/// Never 0 for one thread or more.
fn sum_of(before: u64, thread: u64, turns: u64) -> u64 {
    (before.rotate_left(17) ^ thread ^ turns.wrapping_mul(0x9E37_79B9_7F4A_7C15)) | 1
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

    /// A thread that has run in between, or another one, is not the same sight.
    #[test]
    fn the_same_threads_are_told_from_others() {
        let sum = |threads: &[(u64, u64)]| threads.iter().fold(0, |sum, &(thread, turns)| sum_of(sum, thread, turns));
        let first = sum(&[(0x1000, 5), (0x2000, 9)]);
        assert_eq!(first, sum(&[(0x1000, 5), (0x2000, 9)]));
        for other in [&[(0x1000, 6), (0x2000, 9)][..], &[(0x1000, 5), (0x2000, 11)], &[(0x1000, 5)], &[(0x1000, 5), (0x4000, 9)], &[]] {
            assert_ne!(first, sum(other));
        }
        assert_eq!(sum(&[]), 0);
    }
}
