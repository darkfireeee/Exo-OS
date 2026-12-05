//! On-disk serialization helpers for `repr(C)` recovery structures.
//!
//! These functions keep byte-for-byte conversions in one place and avoid
//! `transmute*` scattered across recovery paths.

use crate::fs::exofs::core::{ExofsError, ExofsResult};
use core::mem::{size_of, MaybeUninit};

/// Copies a POD structure from an already-bounded on-disk buffer.
#[inline]
pub fn read_pod<T: Copy>(bytes: &[u8]) -> ExofsResult<T> {
    let size = size_of::<T>();
    if bytes.len() < size {
        return Err(ExofsError::CorruptedStructure);
    }

    let mut out = MaybeUninit::<T>::uninit();
    // SAFETY: `out` points to `size_of::<T>()` valid, uninitialized bytes.
    // `bytes` was bounded to at least this size, and the regions do not overlap.
    unsafe {
        core::ptr::copy_nonoverlapping(bytes.as_ptr(), out.as_mut_ptr() as *mut u8, size);
        Ok(out.assume_init())
    }
}

/// Serializes a POD structure into a fixed-size array.
#[inline]
pub fn write_pod<T: Copy, const N: usize>(value: &T) -> [u8; N] {
    let mut out = [0u8; N];
    if size_of::<T>() != N {
        return out;
    }

    // SAFETY: `out` contains exactly `N == size_of::<T>()` valid bytes.
    // The copy reads the object byte-wise without creating a typed aliased reference.
    unsafe {
        core::ptr::copy_nonoverlapping(value as *const T as *const u8, out.as_mut_ptr(), N);
    }
    out
}

/// Copies the first `N` bytes of a POD structure.
#[inline]
pub fn prefix_bytes<T: Copy, const N: usize>(value: &T) -> [u8; N] {
    let mut out = [0u8; N];
    if size_of::<T>() < N {
        return out;
    }

    // SAFETY: `value` has at least `N` bytes, checked above. The destination
    // is a local array of `N` bytes with no overlap.
    unsafe {
        core::ptr::copy_nonoverlapping(value as *const T as *const u8, out.as_mut_ptr(), N);
    }
    out
}

/// Zero-initializes a POD structure used solely as a test buffer
/// or on-disk structure composed of scalars.
#[inline]
pub fn zero_pod<T: Copy>() -> T {
    let mut out = MaybeUninit::<T>::uninit();
    // SAFETY: recovery callers use this helper for `repr(C)` structs
    // composed of integers and byte arrays.
    unsafe {
        core::ptr::write_bytes(out.as_mut_ptr() as *mut u8, 0, size_of::<T>());
        out.assume_init()
    }
}
