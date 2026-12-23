//! task_lock.rs — Lock that may be kept during disk transfers.
//!
//! A task waiting for it sleeps instead of spinning: the holder may itself be waiting
//! for the disk, and on a single processor it could otherwise never run again.

use core::sync::atomic::{AtomicBool, Ordering};

use crate::scheduler::sync::held::HeldLock;

/// Attempts before a waiting task gives the processor away.
const SPINS: u32 = 200;

pub(crate) struct TaskLock {
    busy: AtomicBool,
}

/// Released when dropped.
///
/// Reported as a kernel lock: if the task faults while it has it, ExoPhoenix must not
/// kill it and carry on, because nobody could ever take the lock again.
#[must_use]
pub(crate) struct TaskLockGuard<'a> {
    lock: &'a TaskLock,
    _held: HeldLock,
}

impl TaskLock {
    pub(crate) const fn new() -> Self {
        Self {
            busy: AtomicBool::new(false),
        }
    }

    pub(crate) fn try_lock(&self) -> Option<TaskLockGuard<'_>> {
        self.busy
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .ok()
            .map(|_| TaskLockGuard {
                lock: self,
                _held: HeldLock::new(),
            })
    }

    /// Waits as long as needed. Not reentrant; never call it with a spinlock held.
    pub(crate) fn lock(&self) -> TaskLockGuard<'_> {
        loop {
            for _ in 0..SPINS {
                if let Some(guard) = self.try_lock() {
                    return guard;
                }
                core::hint::spin_loop();
            }
            let _ = wait_for_other_task();
        }
    }

    pub(crate) fn is_locked(&self) -> bool {
        self.busy.load(Ordering::Relaxed)
    }
}

impl Drop for TaskLockGuard<'_> {
    fn drop(&mut self) {
        self.lock.busy.store(false, Ordering::Release);
    }
}

/// Lets the task that has the lock run. Returns the time given, in nanoseconds.
#[cfg(not(test))]
pub(crate) fn wait_for_other_task() -> u64 {
    const NAP_NS: u64 = 2_000_000;
    if !crate::scheduler::timer::sleep_ns(NAP_NS) {
        crate::syscall::fast_path::sys_sched_yield();
    }
    NAP_NS
}

#[cfg(test)]
pub(crate) fn wait_for_other_task() -> u64 {
    std::thread::sleep(std::time::Duration::from_millis(2));
    2_000_000
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_one_holder_at_a_time() {
        let lock = TaskLock::new();
        let guard = lock.try_lock();
        assert!(guard.is_some() && lock.is_locked());
        assert!(lock.try_lock().is_none());
        drop(guard);
        assert!(!lock.is_locked());
        drop(lock.lock());
        assert!(lock.try_lock().is_some());
    }

    #[test]
    fn waiting_tasks_get_it_one_after_the_other() {
        static LOCK: TaskLock = TaskLock::new();
        static INSIDE: AtomicBool = AtomicBool::new(false);
        let tasks: std::vec::Vec<_> = (0..4)
            .map(|_| {
                std::thread::spawn(|| {
                    for _ in 0..200 {
                        let _guard = LOCK.lock();
                        assert!(!INSIDE.swap(true, Ordering::Relaxed));
                        std::thread::yield_now();
                        INSIDE.store(false, Ordering::Relaxed);
                    }
                })
            })
            .collect();
        for task in tasks {
            task.join().unwrap();
        }
    }
}
