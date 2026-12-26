// kernel/src/memory/virtual/vma/cow.rs
//
// Copy-on-Write for VMAs — handling CoW breaks and inheritance on fork.
// Layer 0 — no external dependency except `spin`.

use super::descriptor::{VmaDescriptor, VmaFlags};
use core::sync::atomic::{AtomicU64, Ordering};

// ─────────────────────────────────────────────────────────────────────────────
// COW STATISTICS
// ─────────────────────────────────────────────────────────────────────────────

pub struct CowStats {
    pub breaks: AtomicU64,
    pub shared_pages: AtomicU64,
    pub zero_pages: AtomicU64,
    pub fork_copies: AtomicU64,
}

impl Default for CowStats {
    fn default() -> Self {
        Self::new()
    }
}

impl CowStats {
    pub const fn new() -> Self {
        CowStats {
            breaks: AtomicU64::new(0),
            shared_pages: AtomicU64::new(0),
            zero_pages: AtomicU64::new(0),
            fork_copies: AtomicU64::new(0),
        }
    }
}

pub static COW_STATS: CowStats = CowStats::new();

// ─────────────────────────────────────────────────────────────────────────────
// FORK: MARK A VMA AS COW
// ─────────────────────────────────────────────────────────────────────────────

/// On fork, mark a VMA as CoW (disable writes in
/// parent and child page tables — break will occur on first write).
///
/// - Clears the WRITABLE flag from parent PT entries.
/// - Adds the COW flag to parent PT entries.
/// - Child will inherit the same entries (PML4 copy handled elsewhere).
pub fn mark_vma_cow(vma: &mut VmaDescriptor) {
    // The VMA is only writable via the PageTableWalker trait
    // which is called by the fault handler. Here we only mark
    // the descriptor flags — the table walk will be done by address_space::fork().
    if vma.flags.contains(VmaFlags::WRITE) && !vma.flags.contains(VmaFlags::SHARED) {
        vma.flags |= VmaFlags::COW;
    }
    COW_STATS
        .shared_pages
        .fetch_add(vma.n_pages() as u64, Ordering::Relaxed);
}
