// kernel/src/scheduler/sync/spinlock.rs
//
// ═══════════════════════════════════════════════════════════════════════════════
// SpinLock — IRQ-safe spinlocks (Exo-OS · Layer 1)
// ═══════════════════════════════════════════════════════════════════════════════
//
// Two variants:
//   SpinLock<T>        — simple spinlock (no IRQ save)
//   IrqSpinLock<T>     — spinlock + disable IRQ (for IRQ/non-IRQ code)
//
// RULE PREEMPT-01 respected: preemption is implicitly disabled via
// RAII guards.
// ═══════════════════════════════════════════════════════════════════════════════

use core::cell::UnsafeCell;
use core::marker::PhantomData;
use core::ops::{Deref, DerefMut};
use core::sync::atomic::{AtomicU64, Ordering};

use crate::scheduler::core::preempt::PreemptGuard;
use crate::scheduler::sync::held;

// ─────────────────────────────────────────────────────────────────────────────
// SpinLock<T> — simple spinlock
// ─────────────────────────────────────────────────────────────────────────────

pub struct SpinLock<T> {
    /// 0, or the entry of the one that has it (`held.rs`).
    holder: AtomicU64,
    data: UnsafeCell<T>,
}

unsafe impl<T: Send> Send for SpinLock<T> {}
unsafe impl<T: Send> Sync for SpinLock<T> {}

impl<T: Default> Default for SpinLock<T> {
    fn default() -> Self {
        Self::new(T::default())
    }
}

impl<T> SpinLock<T> {
    pub const fn new(value: T) -> Self {
        Self {
            holder: AtomicU64::new(0),
            data: UnsafeCell::new(value),
        }
    }

    #[inline(always)]
    fn address(&self) -> *const () {
        core::ptr::from_ref(&self.holder).cast()
    }

    /// Acquires lock (busy spin).
    pub fn lock(&self) -> SpinLockGuard<'_, T> {
        let preempt = PreemptGuard::new();
        let entry = held::want(self.address(), held::give_back_word);
        // Optimistic check (non-serializing) before LOCK CMPXCHG.
        while self.holder.load(Ordering::Relaxed) != 0 || self.holder.compare_exchange_weak(0, entry, Ordering::Acquire, Ordering::Relaxed).is_err() {
            core::hint::spin_loop();
        }
        SpinLockGuard { lock: self, _preempt: preempt, _pd: PhantomData }
    }

    /// Non-blocking attempt. Returns `None` if lock is already held.
    pub fn try_lock(&self) -> Option<SpinLockGuard<'_, T>> {
        let preempt = PreemptGuard::new();
        let entry = held::want(self.address(), held::give_back_word);
        if self.holder.compare_exchange(0, entry, Ordering::Acquire, Ordering::Relaxed).is_err() {
            held::no_longer(self.address());
            return None;
        }
        Some(SpinLockGuard { lock: self, _preempt: preempt, _pd: PhantomData })
    }

    /// Unlocks without guard (internal).
    unsafe fn unlock(&self) {
        self.holder.store(0, Ordering::Release);
        held::no_longer(self.address());
    }
}

pub struct SpinLockGuard<'a, T> {
    lock: &'a SpinLock<T>,
    _preempt: PreemptGuard,
    _pd: PhantomData<*mut ()>, // !Send
}

impl<'a, T> Deref for SpinLockGuard<'a, T> {
    type Target = T;
    fn deref(&self) -> &T {
        // SAFETY: Guard is alive => lock is held => exclusive access to data.
        unsafe { &*self.lock.data.get() }
    }
}

impl<'a, T> DerefMut for SpinLockGuard<'a, T> {
    fn deref_mut(&mut self) -> &mut T {
        // SAFETY: &mut self guarantees uniqueness; lock is held => exclusivity.
        unsafe { &mut *self.lock.data.get() }
    }
}

impl<'a, T> Drop for SpinLockGuard<'a, T> {
    fn drop(&mut self) {
        // SAFETY: unlock() must be called only once — guaranteed by Drop.
        unsafe {
            self.lock.unlock();
        }
    }
}
