//! The locks of the kernel, and who has them.
//!
//! The kernel depends on this crate under the name `spin`. When the work of a thread is given up after a fault, nothing would
//! ever release its locks: `Mutex` tells the kernel that it is wanted, with what gives it back, before it is taken. Once
//! it is taken, it holds the number that the kernel has answered: whether the thread has it is known at any time, even
//! if the fault comes between two instructions.
//!
//! The final binary provides both hooks. They must not take a lock themselves.

#![no_std]

use core::cell::UnsafeCell;
use core::ops::{Deref, DerefMut};
use core::sync::atomic::{AtomicU64, Ordering};

pub use raw::Once;

/// Gives back the lock at this address if it holds this number. Says whether it did.
pub type GiveBack = unsafe fn(*const (), u64) -> bool;

extern "Rust" {
    fn exo_spin_lock_wanted(lock: *const (), give_back: GiveBack) -> u64;
    fn exo_spin_lock_released(lock: *const ());
}

#[inline(always)]
fn want<T: ?Sized>(lock: &T, give_back: GiveBack) -> u64 {
    // SAFETY: provided by the final binary with this exact signature.
    unsafe { exo_spin_lock_wanted(core::ptr::from_ref(lock).cast(), give_back) }
}

#[inline(always)]
fn no_longer<T: ?Sized>(lock: &T) {
    // SAFETY: provided by the final binary with this exact signature.
    unsafe { exo_spin_lock_released(core::ptr::from_ref(lock).cast()) }
}

// ── Mutex ─────────────────────────────────────────────────────────────────────

#[derive(Default)]
pub struct Mutex<T: ?Sized> {
    /// 0, or the number of the one that has it.
    holder: AtomicU64,
    data: UnsafeCell<T>,
}

// SAFETY: one thread at a time reaches the data.
unsafe impl<T: ?Sized + Send> Send for Mutex<T> {}
// SAFETY: as above.
unsafe impl<T: ?Sized + Send> Sync for Mutex<T> {}

impl<T> Mutex<T> {
    pub const fn new(value: T) -> Self {
        Self { holder: AtomicU64::new(0), data: UnsafeCell::new(value) }
    }
}

/// # Safety
/// `lock` is the `holder` of a `Mutex`.
unsafe fn unlock(lock: *const (), number: u64) -> bool {
    // SAFETY: caller's contract.
    unsafe { &*lock.cast::<AtomicU64>() }.compare_exchange(number, 0, Ordering::Release, Ordering::Relaxed).is_ok()
}

impl<T: ?Sized> Mutex<T> {
    #[inline(always)]
    pub fn lock(&self) -> MutexGuard<'_, T> {
        let number = want(&self.holder, unlock);
        while self.holder.load(Ordering::Relaxed) != 0 || self.holder.compare_exchange_weak(0, number, Ordering::Acquire, Ordering::Relaxed).is_err() {
            core::hint::spin_loop();
        }
        MutexGuard { lock: self, _not_send: core::marker::PhantomData }
    }

    #[inline(always)]
    pub fn try_lock(&self) -> Option<MutexGuard<'_, T>> {
        let number = want(&self.holder, unlock);
        if self.holder.compare_exchange(0, number, Ordering::Acquire, Ordering::Relaxed).is_err() {
            no_longer(&self.holder);
            return None;
        }
        Some(MutexGuard { lock: self, _not_send: core::marker::PhantomData })
    }
}

impl<T: ?Sized + core::fmt::Debug> core::fmt::Debug for Mutex<T> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self.try_lock() {
            Some(guard) => f.debug_tuple("Mutex").field(&&*guard).finish(),
            None => f.write_str("Mutex(<locked>)"),
        }
    }
}

pub struct MutexGuard<'a, T: ?Sized> {
    lock: &'a Mutex<T>,
    /// It is in the list of the thread that has taken it.
    _not_send: core::marker::PhantomData<*mut ()>,
}

// SAFETY: a shared guard only gives shared references.
unsafe impl<T: ?Sized + Sync> Sync for MutexGuard<'_, T> {}

impl<T: ?Sized> Deref for MutexGuard<'_, T> {
    type Target = T;
    #[inline(always)]
    fn deref(&self) -> &T {
        // SAFETY: nobody else has the lock as long as this guard lives.
        unsafe { &*self.lock.data.get() }
    }
}

impl<T: ?Sized> DerefMut for MutexGuard<'_, T> {
    #[inline(always)]
    fn deref_mut(&mut self) -> &mut T {
        // SAFETY: as above, and this guard is not shared.
        unsafe { &mut *self.lock.data.get() }
    }
}

impl<T: ?Sized> Drop for MutexGuard<'_, T> {
    #[inline(always)]
    fn drop(&mut self) {
        self.lock.holder.store(0, Ordering::Release);
        no_longer(&self.lock.holder);
    }
}

// ── RwLock ────────────────────────────────────────────────────────────────────

/// Its readers are only counted: it is written down once it is taken, and a fault between the two would leave it taken.
#[derive(Debug, Default)]
pub struct RwLock<T>(raw::RwLock<T>);

/// Strikes the lock out for as long as it lives, once the raw guard, declared before it, has released it.
struct Held<'a, T>(&'a raw::RwLock<T>);

impl<T> Drop for Held<'_, T> {
    #[inline(always)]
    fn drop(&mut self) {
        no_longer(self.0);
    }
}

/// # Safety
/// `lock` is a `raw::RwLock<T>` that the caller has, to read.
unsafe fn end_read<T>(lock: *const (), _number: u64) -> bool {
    // SAFETY: caller's contract.
    unsafe { (*lock.cast::<raw::RwLock<T>>()).force_read_decrement() };
    true
}

/// # Safety
/// `lock` is a `raw::RwLock<T>` that the caller has, to write.
unsafe fn end_write<T>(lock: *const (), _number: u64) -> bool {
    // SAFETY: caller's contract.
    unsafe { (*lock.cast::<raw::RwLock<T>>()).force_write_unlock() };
    true
}

pub struct RwLockReadGuard<'a, T> {
    raw: raw::RwLockReadGuard<'a, T>,
    _held: Held<'a, T>,
}

pub struct RwLockWriteGuard<'a, T> {
    raw: raw::RwLockWriteGuard<'a, T>,
    _held: Held<'a, T>,
}

impl<T> Deref for RwLockReadGuard<'_, T> {
    type Target = T;
    #[inline(always)]
    fn deref(&self) -> &T {
        &self.raw
    }
}

impl<T> Deref for RwLockWriteGuard<'_, T> {
    type Target = T;
    #[inline(always)]
    fn deref(&self) -> &T {
        &self.raw
    }
}

impl<T> DerefMut for RwLockWriteGuard<'_, T> {
    #[inline(always)]
    fn deref_mut(&mut self) -> &mut T {
        &mut self.raw
    }
}

impl<T> RwLock<T> {
    pub const fn new(value: T) -> Self {
        Self(raw::RwLock::new(value))
    }

    #[inline(always)]
    pub fn read(&self) -> RwLockReadGuard<'_, T> {
        let raw = self.0.read();
        want(&self.0, end_read::<T>);
        RwLockReadGuard { raw, _held: Held(&self.0) }
    }

    #[inline(always)]
    pub fn write(&self) -> RwLockWriteGuard<'_, T> {
        let raw = self.0.write();
        want(&self.0, end_write::<T>);
        RwLockWriteGuard { raw, _held: Held(&self.0) }
    }
}
