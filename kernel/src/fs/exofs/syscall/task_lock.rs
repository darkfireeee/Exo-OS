//! task_lock.rs — Lock that may be kept during disk transfers.
//!
//! A task waiting for it sleeps instead of spinning: the holder may itself be waiting
//! for the disk, and on a single processor it could otherwise never run again.

use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use crate::scheduler::sync::held::HeldLock;

/// Attempts before a waiting task gives the processor away.
const SPINS: u32 = 200;

pub(crate) struct TaskLock {
    busy: AtomicBool,
    /// The task that has it, once it has started to use it.
    owner: AtomicU64,
}

/// Tasks that have a `TaskLock`, one entry per lock taken; 0 for a free entry. There are
/// only a few of these locks in the kernel.
static HOLDERS: [AtomicU64; 8] = [const { AtomicU64::new(0) }; 8];

/// Number of `TaskLock` the current task has. Too low, never too high, if `HOLDERS` is full.
pub(crate) fn held_by_current_task() -> u32 {
    let task = current_task();
    HOLDERS
        .iter()
        .filter(|holder| task != 0 && holder.load(Ordering::Relaxed) == task)
        .count() as u32
}

/// True if the current task has nothing that others spin for: it may sleep.
#[cfg(not(test))]
pub(crate) fn may_wait() -> bool {
    // SAFETY: the current thread is alive.
    unsafe { crate::scheduler::core::switch::current_thread_raw().as_ref() }.is_some_and(|thread| thread.held_locks() == held_by_current_task())
}

#[cfg(test)]
pub(crate) fn may_wait() -> bool {
    true
}

/// Identifies the current task; 0 before the first one.
#[cfg(not(test))]
fn current_task() -> u64 {
    crate::scheduler::core::switch::current_thread_raw() as u64
}

#[cfg(test)]
fn current_task() -> u64 {
    std::thread_local!(static HERE: u8 = const { 0 });
    HERE.with(|here| core::ptr::from_ref(here) as u64)
}

/// Records the current task as a holder. `None` if there is no free entry.
fn add_holder() -> Option<&'static AtomicU64> {
    let task = current_task();
    HOLDERS.iter().find(|holder| {
        task != 0
            && holder
                .compare_exchange(0, task, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
    })
}

/// Released when dropped.
///
/// Reported as a kernel lock: if the task faults while it has it, ExoPhoenix must not
/// kill it and carry on, because nobody could ever take the lock again.
#[must_use]
pub(crate) struct TaskLockGuard<'a> {
    lock: &'a TaskLock,
    holder: Option<&'static AtomicU64>,
    _held: HeldLock,
}

impl TaskLock {
    pub(crate) const fn new() -> Self {
        Self {
            busy: AtomicBool::new(false),
            owner: AtomicU64::new(0),
        }
    }

    pub(crate) fn try_lock(&self) -> Option<TaskLockGuard<'_>> {
        self.busy
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .ok()
            .map(|_| {
                self.owner.store(current_task(), Ordering::Relaxed);
                TaskLockGuard {
                    lock: self,
                    holder: add_holder(),
                    _held: HeldLock::new(),
                }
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

    /// True if the current task has it.
    pub(crate) fn is_mine(&self) -> bool {
        self.is_locked() && self.owner.load(Ordering::Relaxed) == current_task()
    }

    pub(crate) fn is_locked(&self) -> bool {
        self.busy.load(Ordering::Relaxed)
    }
}

impl Drop for TaskLockGuard<'_> {
    fn drop(&mut self) {
        if let Some(holder) = self.holder {
            holder.store(0, Ordering::Relaxed);
        }
        self.lock.owner.store(0, Ordering::Relaxed);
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
        assert!(guard.is_some() && lock.is_locked() && lock.is_mine());
        std::thread::scope(|scope| scope.spawn(|| assert!(lock.is_locked() && !lock.is_mine())).join().unwrap());
        assert!(lock.try_lock().is_none());
        drop(guard);
        assert!(!lock.is_locked() && !lock.is_mine());
        drop(lock.lock());
        assert!(lock.try_lock().is_some());
    }

    #[test]
    fn only_the_locks_of_the_current_task_are_counted() {
        let (first, second) = (TaskLock::new(), TaskLock::new());
        assert_eq!(held_by_current_task(), 0);
        let one = first.lock();
        let two = second.try_lock();
        assert_eq!(held_by_current_task(), 2);
        std::thread::spawn(|| assert_eq!(held_by_current_task(), 0)).join().unwrap();
        drop(one);
        assert_eq!(held_by_current_task(), 1);
        drop(two);
        assert_eq!(held_by_current_task(), 0);
    }

    #[test]
    fn more_locks_than_entries_are_never_counted_twice() {
        let locks: std::vec::Vec<TaskLock> = (0..HOLDERS.len() + 3).map(|_| TaskLock::new()).collect();
        let guards: std::vec::Vec<_> = locks.iter().map(TaskLock::lock).collect();
        assert!(held_by_current_task() as usize <= HOLDERS.len());
        drop(guards);
        assert_eq!(held_by_current_task(), 0);
        assert!(HOLDERS.iter().all(|holder| holder.load(Ordering::Relaxed) != current_task()));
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
