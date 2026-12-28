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
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use crate::scheduler::core::preempt::PreemptGuard;
use crate::scheduler::sync::held;

// ─────────────────────────────────────────────────────────────────────────────
// SpinLock<T> — simple spinlock
// ─────────────────────────────────────────────────────────────────────────────

#[repr(C)]
struct Head {
    /// 0, or the entry of the one that has it (`held.rs`).
    holder: AtomicU64,
    was_cut: AtomicBool,
}

pub struct SpinLock<T> {
    head: Head,
    data: UnsafeCell<T>,
}

/// # Safety
/// `lock` is the `head` of a `SpinLock`.
pub(super) unsafe fn give_back(lock: *const (), entry: u64) -> bool {
    // SAFETY: caller's contract.
    let head = unsafe { &*lock.cast::<Head>() };
    let has_it = head.holder.load(Ordering::Relaxed) == entry;
    if has_it {
        head.was_cut.store(true, Ordering::Relaxed);
        head.holder.store(0, Ordering::Release);
    }
    has_it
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
            head: Head { holder: AtomicU64::new(0), was_cut: AtomicBool::new(false) },
            data: UnsafeCell::new(value),
        }
    }

    #[inline(always)]
    fn address(&self) -> *const () {
        core::ptr::from_ref(&self.head).cast()
    }

    /// Whoever had it was stopped by a fault of the kernel, maybe in the middle of a change. True until
    /// [`Self::is_sound_again`].
    pub fn was_cut(&self) -> bool {
        self.head.was_cut.load(Ordering::Relaxed)
    }

    /// What it protects was made again.
    pub fn is_sound_again(&self) {
        self.head.was_cut.store(false, Ordering::Relaxed);
    }

    /// As after a fault of the kernel while somebody had it.
    #[cfg(test)]
    pub fn cut(&self) {
        self.head.was_cut.store(true, Ordering::Relaxed);
    }

    /// Acquires lock (busy spin).
    pub fn lock(&self) -> SpinLockGuard<'_, T> {
        let preempt = PreemptGuard::new();
        let entry = held::want(self.address(), give_back);
        let mut waiting = spin::Waiting::new();
        // Optimistic check (non-serializing) before LOCK CMPXCHG.
        while self.head.holder.load(Ordering::Relaxed) != 0 || self.head.holder.compare_exchange_weak(0, entry, Ordering::Acquire, Ordering::Relaxed).is_err() {
            if waiting.look(self.address(), &self.head.holder) {
                self.head.was_cut.store(true, Ordering::Relaxed);
            }
            core::hint::spin_loop();
        }
        SpinLockGuard { lock: self, _preempt: preempt, _pd: PhantomData }
    }

    /// Non-blocking attempt. Returns `None` if lock is already held.
    pub fn try_lock(&self) -> Option<SpinLockGuard<'_, T>> {
        let preempt = PreemptGuard::new();
        let entry = held::want(self.address(), give_back);
        if self.head.holder.compare_exchange(0, entry, Ordering::Acquire, Ordering::Relaxed).is_err() {
            held::no_longer(self.address());
            return None;
        }
        Some(SpinLockGuard { lock: self, _preempt: preempt, _pd: PhantomData })
    }

    /// Unlocks without guard (internal).
    unsafe fn unlock(&self) {
        self.head.holder.store(0, Ordering::Release);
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
