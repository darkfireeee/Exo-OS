//! `spin` 0.9 with held-lock accounting.
//!
//! The kernel depends on this crate under the name `spin`, so every `spin::Mutex` and
//! `spin::RwLock` reports its acquisitions and releases. ExoPhoenix relies on that count: a task
//! that faults in Ring 0 may be killed only while it holds no kernel lock, because nothing would
//! ever release it.
//!
//! The final binary provides both hooks. They run with the lock held (acquire) or just after it
//! was released, so they must not take a lock themselves.

#![no_std]

use core::ops::{Deref, DerefMut};

pub use raw::Once;

extern "Rust" {
    fn exo_spin_lock_acquired();
    fn exo_spin_lock_released();
}

/// Reports one held lock for as long as it lives.
///
/// Guards declare it after the raw guard: fields drop in declaration order, so the lock is
/// already free when the release is reported and a fault in between still counts as "held".
struct Held;

impl Held {
    #[inline(always)]
    fn new() -> Self {
        // SAFETY: provided by the final binary with this exact signature.
        unsafe { exo_spin_lock_acquired() };
        Self
    }
}

impl Drop for Held {
    #[inline(always)]
    fn drop(&mut self) {
        // SAFETY: provided by the final binary with this exact signature.
        unsafe { exo_spin_lock_released() };
    }
}

macro_rules! guard {
    ($name:ident, $raw:ty) => {
        pub struct $name<'a, T: ?Sized> {
            raw: $raw,
            _held: Held,
        }

        impl<T: ?Sized> Deref for $name<'_, T> {
            type Target = T;
            #[inline(always)]
            fn deref(&self) -> &T {
                &self.raw
            }
        }
    };
}

macro_rules! guard_mut {
    ($name:ident) => {
        impl<T: ?Sized> DerefMut for $name<'_, T> {
            #[inline(always)]
            fn deref_mut(&mut self) -> &mut T {
                &mut self.raw
            }
        }
    };
}

guard!(MutexGuard, raw::MutexGuard<'a, T>);
guard!(RwLockReadGuard, raw::RwLockReadGuard<'a, T>);
guard!(RwLockWriteGuard, raw::RwLockWriteGuard<'a, T>);
guard_mut!(MutexGuard);
guard_mut!(RwLockWriteGuard);

#[derive(Debug, Default)]
pub struct Mutex<T: ?Sized>(raw::Mutex<T>);

impl<T> Mutex<T> {
    #[inline(always)]
    pub const fn new(value: T) -> Self {
        Self(raw::Mutex::new(value))
    }
}

impl<T: ?Sized> Mutex<T> {
    #[inline(always)]
    pub fn lock(&self) -> MutexGuard<'_, T> {
        // Reported before spinning: an early count can only make ExoPhoenix more cautious.
        let _held = Held::new();
        MutexGuard { raw: self.0.lock(), _held }
    }

    #[inline(always)]
    pub fn try_lock(&self) -> Option<MutexGuard<'_, T>> {
        let _held = Held::new();
        Some(MutexGuard { raw: self.0.try_lock()?, _held })
    }
}

#[derive(Debug, Default)]
pub struct RwLock<T: ?Sized>(raw::RwLock<T>);

impl<T> RwLock<T> {
    #[inline(always)]
    pub const fn new(value: T) -> Self {
        Self(raw::RwLock::new(value))
    }
}

impl<T: ?Sized> RwLock<T> {
    #[inline(always)]
    pub fn read(&self) -> RwLockReadGuard<'_, T> {
        let _held = Held::new();
        RwLockReadGuard { raw: self.0.read(), _held }
    }

    #[inline(always)]
    pub fn write(&self) -> RwLockWriteGuard<'_, T> {
        let _held = Held::new();
        RwLockWriteGuard { raw: self.0.write(), _held }
    }
}
