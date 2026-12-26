// ipc/shared_memory/pool.rs — Pre-allocated SHM page pool for Exo-OS
//
// Static pool of SHM_POOL_PAGES (256) pages of 4 KiB each.
// O(1) allocations via occupancy bitmap (AtomicU64 x MAX_POOL_WORDS).
// Invariant: all pages have the NO_COW flag set.
//
// Performance constraint: alloc < 100 ns (lock-free CAS on bitmap)

use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use crate::ipc::core::constants::SHM_POOL_PAGES;
use crate::ipc::shared_memory::page::{PageFlags, PhysAddr, ShmPage, PAGE_SIZE};

// ---------------------------------------------------------------------------
// Allocation bitmap — 256 pages = 4 64-bit words
// ---------------------------------------------------------------------------

/// Number of u64 words in bitmap (SHM_POOL_PAGES / 64)
pub const POOL_BITMAP_WORDS: usize = SHM_POOL_PAGES / 64;

/// Base physical address of pool (fixed at startup by init_shm_pool())
static POOL_BASE_PHYS: AtomicU64 = AtomicU64::new(0);

/// Free slots bitmap (bit=1 -> free, bit=0 -> occupied)
static POOL_BITMAP: [AtomicU64; POOL_BITMAP_WORDS] = [
    AtomicU64::new(u64::MAX),
    AtomicU64::new(u64::MAX),
    AtomicU64::new(u64::MAX),
    AtomicU64::new(u64::MAX),
];

/// Page descriptors
static POOL_PAGES: [ShmPage; SHM_POOL_PAGES] = {
    const INIT: ShmPage = ShmPage::new_uninit();
    [INIT; SHM_POOL_PAGES]
};

/// Free page counter (approximate, for fast diagnostics)
static POOL_FREE_COUNT: AtomicUsize = AtomicUsize::new(SHM_POOL_PAGES);

// ---------------------------------------------------------------------------
// Initialization
// ---------------------------------------------------------------------------

/// Initializes the SHM pool with a base physical address.
/// To be called once at kernel startup (from ipc_init()).
///
/// # SAFETY
/// Must be called BEFORE any SHM allocation. `base_phys` must point
/// to a physical region of `SHM_POOL_PAGES * PAGE_SIZE` bytes reserved
/// by the memory manager.
pub unsafe fn init_shm_pool(base_phys: u64) {
    POOL_BASE_PHYS.store(base_phys, Ordering::Relaxed);

    for i in 0..SHM_POOL_PAGES {
        let phys = PhysAddr(base_phys + (i * PAGE_SIZE) as u64);
        POOL_PAGES[i].init(phys, i as u32, PageFlags::SHM_DEFAULT);
    }

    // Mark all pages as free
    for w in POOL_BITMAP.iter() {
        w.store(u64::MAX, Ordering::Release);
    }
    POOL_FREE_COUNT.store(SHM_POOL_PAGES, Ordering::Release);
}

// ---------------------------------------------------------------------------
// Page allocation / deallocation
// ---------------------------------------------------------------------------

/// Returns physical address of page `page_idx`.
pub fn shm_page_phys(page_idx: usize) -> Option<PhysAddr> {
    if page_idx < SHM_POOL_PAGES {
        Some(POOL_PAGES[page_idx].phys())
    } else {
        None
    }
}
