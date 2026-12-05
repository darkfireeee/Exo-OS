//! fixed_vec.rs — Fixed-capacity vector without heap allocation (#![no_std])
//!
//! Compliant with Exo-OS rule OOM-02:
//! Any attempt to insert beyond capacity fails cleanly (fail-closed)
//! via `try_push()` returning the value intact in `Err(T)`.

use core::mem::MaybeUninit;
use core::ops::{Deref, DerefMut};

/// Stack/inline-stored vector of maximum size `N`
pub struct FixedVec<T, const N: usize> {
    data: [MaybeUninit<T>; N],
    len: usize,
}

impl<T, const N: usize> FixedVec<T, N> {
    /// Creates a new empty `FixedVec`
    pub const fn new() -> Self {
        Self {
            // SAFETY: An uninitialized `MaybeUninit` array is valid.
            data: unsafe { MaybeUninit::uninit().assume_init() },
            len: 0,
        }
    }

    /// Attempts to insert an element. Returns `Err(value)` if capacity `N` is reached.
    #[inline]
    pub fn try_push(&mut self, value: T) -> Result<(), T> {
        if self.len >= N {
            Err(value)
        } else {
            self.data[self.len].write(value);
            self.len += 1;
            Ok(())
        }
    }

    /// Removes the last inserted element, or `None` if empty.
    #[inline]
    pub fn pop(&mut self) -> Option<T> {
        if self.len == 0 {
            None
        } else {
            self.len -= 1;
            // SAFETY: The element at `self.len` was initialized during a `try_push`.
            unsafe { Some(self.data[self.len].assume_init_read()) }
        }
    }

    /// Number of elements currently present
    #[inline(always)]
    pub const fn len(&self) -> usize {
        self.len
    }

    /// True if the vector contains no elements
    #[inline(always)]
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// True if the vector has reached its maximum capacity `N`
    #[inline(always)]
    pub const fn is_full(&self) -> bool {
        self.len >= N
    }

    /// Statically allocated maximum capacity
    #[inline(always)]
    pub const fn capacity(&self) -> usize {
        N
    }

    /// Resets length to zero by dropping all existing elements
    pub fn clear(&mut self) {
        while self.pop().is_some() {}
    }

    /// View as an immutable slice
    #[inline]
    pub fn as_slice(&self) -> &[T] {
        // SAFETY: The first `self.len` elements are initialized.
        unsafe {
            let slice_ptr = self.data.as_ptr() as *const T;
            core::slice::from_raw_parts(slice_ptr, self.len)
        }
    }

    /// View as a mutable slice
    #[inline]
    pub fn as_mut_slice(&mut self) -> &mut [T] {
        // SAFETY: The first `self.len` elements are initialized.
        unsafe {
            let slice_ptr = self.data.as_mut_ptr() as *mut T;
            core::slice::from_raw_parts_mut(slice_ptr, self.len)
        }
    }
}

impl<T, const N: usize> Default for FixedVec<T, N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T, const N: usize> Deref for FixedVec<T, N> {
    type Target = [T];

    #[inline]
    fn deref(&self) -> &Self::Target {
        self.as_slice()
    }
}

impl<T, const N: usize> DerefMut for FixedVec<T, N> {
    #[inline]
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.as_mut_slice()
    }
}

impl<T, const N: usize> Drop for FixedVec<T, N> {
    fn drop(&mut self) {
        self.clear();
    }
}

impl<T: Clone, const N: usize> Clone for FixedVec<T, N> {
    fn clone(&self) -> Self {
        let mut new_vec = Self::new();
        for item in self.as_slice() {
            let _ = new_vec.try_push(item.clone());
        }
        new_vec
    }
}
