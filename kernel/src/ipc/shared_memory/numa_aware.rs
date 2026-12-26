// ipc/shared_memory/numa_aware.rs — SHM allocation with NUMA affinity for Exo-OS
//
// On NUMA (Non-Uniform Memory Access) systems, allocating shared memory
// on the requesting process's NUMA node significantly improves performance.
//
// This module maintains:
//   - A partition of the SHM pool per NUMA node (NUMA_PAGES_PER_NODE pages each)
//   - Independent allocation bitmaps per node
//   - Fallback to the global pool if the local node is exhausted
//   - NUMA hit/miss statistics
//
// Configuration:
//   MAX_NUMA_NODES = 8 (suited for most servers)
//   NUMA_PAGES_PER_NODE = SHM_POOL_PAGES / MAX_NUMA_NODES = 32 pages per node

use core::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};

use crate::ipc::core::constants::SHM_POOL_PAGES;

// ---------------------------------------------------------------------------
// NUMA configuration
// ---------------------------------------------------------------------------

/// Maximum number of supported NUMA nodes
pub const MAX_NUMA_NODES: usize = 8;

/// SHM pages allocated per NUMA node
pub const NUMA_PAGES_PER_NODE: usize = SHM_POOL_PAGES / MAX_NUMA_NODES; // 32

// ---------------------------------------------------------------------------
// NUMA node bitmap
// ---------------------------------------------------------------------------

/// Number of u64 words for a node's bitmap (32 pages = 1 word)
pub const NUMA_BITMAP_WORDS: usize = (NUMA_PAGES_PER_NODE + 63) / 64; // = 1

/// Allocation bitmap for a NUMA node
#[repr(C, align(64))]
pub struct NumaBitmap {
    /// bits[i] = 1 -> local page i free, 0 -> occupied
    bits: [AtomicU64; NUMA_BITMAP_WORDS],
    /// Start offset in the global pool (page_index_base + local_offset)
    page_base: AtomicU32,
    /// Number of free pages in this node
    free_count: AtomicUsize,
    _pad: [u8; 20],
}

// SAFETY: all fields are atomic or write-once (page_base)
unsafe impl Sync for NumaBitmap {}
unsafe impl Send for NumaBitmap {}

impl NumaBitmap {
    pub const fn new() -> Self {
        const INIT_ATOMIC: AtomicU64 = AtomicU64::new(0);
        Self {
            bits: [INIT_ATOMIC; NUMA_BITMAP_WORDS],
            page_base: AtomicU32::new(0),
            free_count: AtomicUsize::new(0),
            _pad: [0u8; 20],
        }
    }

    /// Initializes the bitmap: `base` = first pool index of this node.
    pub fn init(&self, base: usize) {
        self.page_base.store(base as u32, Ordering::Relaxed);
        // Mark all pages as free (1 = free)
        let full_words = NUMA_PAGES_PER_NODE / 64;
        let rem = NUMA_PAGES_PER_NODE % 64;
        for w in 0..full_words {
            self.bits[w].store(u64::MAX, Ordering::Relaxed);
        }
        if rem > 0 {
            // Only `rem` valid bits in the last word
            self.bits[full_words].store((1u64 << rem) - 1, Ordering::Relaxed);
        }
        self.free_count
            .store(NUMA_PAGES_PER_NODE, Ordering::Release);
    }
}

// ---------------------------------------------------------------------------
// NUMA statistics
// ---------------------------------------------------------------------------

#[repr(C, align(64))]
pub struct NumaStats {
    /// Allocations satisfied on the local node
    pub local_hits: AtomicU64,
    /// Allocations falling back to global pool (NUMA miss)
    pub remote_misses: AtomicU64,
    /// Frees on the local node
    pub local_frees: AtomicU64,
    /// Frees on another node (migration)
    pub remote_frees: AtomicU64,
    _pad: [u8; 32],
}

impl NumaStats {
    pub const fn new() -> Self {
        Self {
            local_hits: AtomicU64::new(0),
            remote_misses: AtomicU64::new(0),
            local_frees: AtomicU64::new(0),
            remote_frees: AtomicU64::new(0),
            _pad: [0u8; 32],
        }
    }
}

// ---------------------------------------------------------------------------
// Global NUMA manager
// ---------------------------------------------------------------------------

/// NUMA manager: partitions the SHM pool among MAX_NUMA_NODES nodes.
pub struct NumaManager {
    nodes: [NumaBitmap; MAX_NUMA_NODES],
    /// Number of active NUMA nodes (detected at boot)
    active_nodes: AtomicUsize,
    pub stats: NumaStats,
    initialized: AtomicU32,
}

// SAFETY: NumaBitmap is Sync, NumaStats is Sync
unsafe impl Sync for NumaManager {}
unsafe impl Send for NumaManager {}

impl NumaManager {
    pub const fn new() -> Self {
        const INIT_NODE: NumaBitmap = NumaBitmap::new();
        Self {
            nodes: [INIT_NODE; MAX_NUMA_NODES],
            active_nodes: AtomicUsize::new(0),
            stats: NumaStats::new(),
            initialized: AtomicU32::new(0),
        }
    }

    /// Initializes the NUMA manager by partitioning the SHM pool.
    /// `n_nodes` = number of detected NUMA nodes (1 if non-NUMA).
    ///
    /// # SAFETY
    /// Must be called once after `init_shm_pool()`.
    pub unsafe fn init(&self, n_nodes: usize) {
        if n_nodes == 0 {
            return;
        }
        let nodes = n_nodes.min(MAX_NUMA_NODES);
        self.active_nodes.store(nodes, Ordering::Relaxed);

        for i in 0..nodes {
            let base = i * NUMA_PAGES_PER_NODE;
            self.nodes[i].init(base);
        }

        self.initialized.store(1, Ordering::Release);
    }

}

/// Global NUMA manager instance
pub static NUMA_MANAGER: NumaManager = NumaManager::new();

// ---------------------------------------------------------------------------
// High-level public API
// ---------------------------------------------------------------------------

/// Initializes the NUMA manager with `n_nodes` nodes.
/// To be called from ipc_init() after init_shm_pool().
pub unsafe fn numa_init(n_nodes: usize) {
    NUMA_MANAGER.init(n_nodes);
}
