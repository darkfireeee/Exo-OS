//! task_lock.rs — Lock that may be kept during disk transfers.
//!
//! A task waiting for it sleeps instead of spinning: the holder may itself be waiting
//! for the disk, and on a single processor it could otherwise never run again.

use core::sync::atomic::{AtomicU64, Ordering};

use crate::scheduler::sync::held::HeldLock;

/// Attempts before a waiting task gives the processor away.
const SPINS: u32 = 200;

pub(crate) struct TaskLock {
    /// The task that has it, or 0.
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
    !crate::scheduler::core::switch::current_thread_raw().is_null() && crate::scheduler::sync::held::count() == held_by_current_task()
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
/// In the list of locks of the task: if its work is given up after a fault, nobody else could
/// ever give it back.
#[must_use]
pub(crate) struct TaskLockGuard<'a> {
    lock: &'a TaskLock,
    holder: Option<&'static AtomicU64>,
    _held: HeldLock,
}

impl TaskLock {
    pub(crate) const fn new() -> Self {
        Self {
            owner: AtomicU64::new(0),
        }
    }

    pub(crate) fn try_lock(&self) -> Option<TaskLockGuard<'_>> {
        // Written down first: a fault may come as soon as it is taken.
        let held = HeldLock::new(core::ptr::from_ref(self).cast(), give_back);
        // 1: before the first task.
        self.owner
            .compare_exchange(0, current_task().max(1), Ordering::Acquire, Ordering::Relaxed)
            .ok()
            .map(|_| TaskLockGuard { lock: self, holder: add_holder(), _held: held })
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
        self.owner.load(Ordering::Relaxed) == current_task().max(1)
    }

    pub(crate) fn is_locked(&self) -> bool {
        self.owner.load(Ordering::Relaxed) != 0
    }

    /// As when the work of the current task, that has it, is given up after a fault. It does nothing more.
    #[cfg(test)]
    pub(crate) fn give_up(&self) {
        // SAFETY: this lock.
        assert!(unsafe { give_back(core::ptr::from_ref(self).cast(), 0) });
    }
}

/// Gives back a lock whose guard will never be dropped, if the current task has it.
///
/// # Safety
/// `lock` is a `TaskLock`.
unsafe fn give_back(lock: *const (), _entry: u64) -> bool {
    let task = current_task();
    // SAFETY: caller's contract.
    let lock = unsafe { &*lock.cast::<TaskLock>() };
    if !lock.is_mine() {
        return false;
    }
    if let Some(holder) = HOLDERS.iter().find(|holder| holder.load(Ordering::Relaxed) == task) {
        holder.store(0, Ordering::Relaxed);
    }
    lock.owner.store(0, Ordering::Release);
    true
}

impl Drop for TaskLockGuard<'_> {
    fn drop(&mut self) {
        if let Some(holder) = self.holder {
            holder.store(0, Ordering::Relaxed);
        }
        self.lock.owner.store(0, Ordering::Release);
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
    use core::sync::atomic::AtomicBool;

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
    fn a_lock_whose_guard_is_gone_comes_back() {
        let lock = TaskLock::new();
        core::mem::forget(lock.lock());
        // SAFETY: a lock of this test.
        let give = || unsafe { give_back(core::ptr::from_ref(&lock).cast(), 0) };
        assert!(!std::thread::scope(|scope| scope.spawn(give).join().unwrap()), "another task does not have it");
        assert_eq!((give(), give()), (true, false));
        assert_eq!((lock.is_locked(), held_by_current_task()), (false, 0));
        drop(lock.try_lock().expect("it is free"));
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
