//! The entry of a page that is closed before anything is there (`mprotect(PROT_NONE)` of memory never touched):
//! not present, and told apart from a page that nobody has asked for by the bits 11:9. The guard pages of the kernel
//! stacks are only pages that are not mapped.

use core::sync::atomic::{AtomicU64, Ordering};

/// Bits 11:9 of a guard entry.
const GUARD_PTE_TAG: u64 = 0b111 << 9;
/// Mask for bits 11:9.
const GUARD_PTE_MASK: u64 = 0b111 << 9;
/// A guard page entry: PRESENT=0, tag=0b111.
pub const GUARD_PTE_VALUE: u64 = GUARD_PTE_TAG;

/// Writes a guard entry into `pte_ptr`. The caller flushes the address.
///
/// # Safety
/// `pte_ptr` must point to a valid level 1 entry.
pub unsafe fn write_guard_pte(pte_ptr: *mut u64) {
    // The processors read the tables by themselves, at any time: they see the whole entry, or nothing of it.
    // SAFETY: contract of this function.
    unsafe { AtomicU64::from_ptr(pte_ptr) }.store(GUARD_PTE_VALUE, Ordering::Release);
}

/// Returns `true` if `pte` is a guard entry (non-present + correct tag).
#[inline]
pub fn is_guard_pte(pte: u64) -> bool {
    (pte & 1 == 0) && (pte & GUARD_PTE_MASK == GUARD_PTE_TAG)
}
