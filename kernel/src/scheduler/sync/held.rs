// kernel/src/scheduler/sync/held.rs
//
// Per-task count of the kernel locks currently held.
//
// ExoPhoenix may kill a task that faults in Ring 0 only while it holds no lock: the kernel does
// not unwind, so nobody would ever release it. The count lives in the TCB rather than per CPU
// because some locks (KMutex, ExoFS commit, network window) stay held while the task sleeps.
//
// SpinLock, IrqSpinLock and the run queue are not reported here: PreemptGuard already counts them.

use crate::scheduler::core::task::ThreadControlBlock;
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

/// Offset of the counter inside `_cold_reserve` (absolute TCB offset 156, bytes 12..16 unused).
const HELD_LOCKS_COLD_OFFSET: usize = 12;

/// Off during early boot: GS is not usable yet, so the current task cannot be read.
static TRACKING: AtomicBool = AtomicBool::new(false);

/// Starts the accounting. Call once every CPU has its per-CPU area and a current task.
pub fn enable_tracking() {
    TRACKING.store(true, Ordering::Release);
}

pub fn tracking_enabled() -> bool {
    TRACKING.load(Ordering::Acquire)
}

impl ThreadControlBlock {
    #[inline(always)]
    fn held_locks_cell(&self) -> &AtomicU32 {
        // SAFETY: bytes 12..16 of `_cold_reserve` are reserved for this counter, 4-byte aligned
        // (absolute offset 156 in a 64-byte aligned TCB) and only accessed through this cell.
        unsafe { &*(self._cold_reserve.as_ptr().add(HELD_LOCKS_COLD_OFFSET) as *const AtomicU32) }
    }

    /// Number of kernel locks this task holds, `PreemptGuard`-based locks excluded.
    #[inline(always)]
    pub fn held_locks(&self) -> u32 {
        self.held_locks_cell().load(Ordering::Relaxed)
    }

    // Plain load/store: only the CPU running the task writes the counter, and an interrupt on that
    // CPU leaves it unchanged because its own locks are released before it returns.
    #[inline(always)]
    pub fn note_lock_acquired(&self) {
        let held = self.held_locks();
        self.held_locks_cell().store(held.saturating_add(1), Ordering::Relaxed);
    }

    #[inline(always)]
    pub fn note_lock_released(&self) {
        let held = self.held_locks();
        self.held_locks_cell().store(held.saturating_sub(1), Ordering::Relaxed);
    }
}

#[inline(always)]
fn with_current_task(f: impl FnOnce(&ThreadControlBlock)) {
    if !TRACKING.load(Ordering::Relaxed) {
        return;
    }
    // SAFETY: tracking is on, so GS points to this CPU's per-CPU area.
    let tcb = unsafe { crate::arch::x86_64::smp::percpu::read_current_tcb() };
    if tcb != 0 {
        // SAFETY: a non-null `current_tcb` is the live TCB of the task running on this CPU.
        f(unsafe { &*(tcb as *const ThreadControlBlock) });
    }
}

/// Reports a hand-written lock as taken. Pair with [`lock_released`].
#[inline(always)]
pub fn lock_acquired() {
    with_current_task(ThreadControlBlock::note_lock_acquired);
}

#[inline(always)]
pub fn lock_released() {
    with_current_task(ThreadControlBlock::note_lock_released);
}

/// Hook of the `spin` crate (`libs/exo-spin`).
#[no_mangle]
extern "Rust" fn exo_spin_lock_acquired() {
    lock_acquired();
}

/// Hook of the `spin` crate (`libs/exo-spin`).
#[no_mangle]
extern "Rust" fn exo_spin_lock_released() {
    lock_released();
}

/// Reports one held lock for as long as it lives, for guards of blocking locks.
pub struct HeldLock(());

impl HeldLock {
    #[inline(always)]
    pub fn new() -> Self {
        lock_acquired();
        Self(())
    }
}

impl Drop for HeldLock {
    #[inline(always)]
    fn drop(&mut self) {
        lock_released();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scheduler::core::task::{Priority, ProcessId, SchedPolicy, ThreadId};

    fn tcb() -> ThreadControlBlock {
        ThreadControlBlock::new(
            ThreadId(1),
            ProcessId(1),
            SchedPolicy::Normal,
            Priority::NORMAL_DEFAULT,
            0,
            0x8000,
        )
    }

    #[test]
    fn new_task_holds_no_lock() {
        assert_eq!(tcb().held_locks(), 0);
    }

    #[test]
    fn nested_locks_are_counted() {
        let task = tcb();
        task.note_lock_acquired();
        task.note_lock_acquired();
        task.note_lock_released();
        assert_eq!(task.held_locks(), 1);
    }

    #[test]
    fn release_of_a_lock_taken_before_tracking_does_not_underflow() {
        let task = tcb();
        task.note_lock_released();
        assert_eq!(task.held_locks(), 0);
        task.note_lock_acquired();
        assert_eq!(task.held_locks(), 1);
    }

    #[test]
    fn count_leaves_neighbouring_tcb_fields_untouched() {
        let task = tcb();
        let kstack = task.kstack_top();
        for _ in 0..1000 {
            task.note_lock_acquired();
        }
        assert_eq!((task.held_locks(), task.kstack_top()), (1000, kstack));
    }
}
