// kernel/src/memory/physical/allocator/numa_aware.rs
//
// NUMA-aware allocator — buddy wrapping with local-first policy.
// Implements policies: Local-First, Interleave, Bind.
// Layer 0 — no external dependencies except `spin`.

use core::sync::atomic::{AtomicBool, Ordering};
use spin::Mutex;

use crate::memory::physical::allocator::numa_hints::{NumaNode};

// ─────────────────────────────────────────────────────────────────────────────
// NUMA-AWARE ALLOCATOR
// ─────────────────────────────────────────────────────────────────────────────

/// NUMA-aware allocator: orchestrates buddy calls according to policy.
pub struct NumaAllocator {
    inner: Mutex<NumaAllocatorInner>,
    enabled: AtomicBool,
}

struct NumaAllocatorInner {
    /// Active nodes (u8 bitmask — max 8 nodes covered).
    active_nodes: u8,
    n_nodes: usize,
}

// SAFETY: NumaAllocator is thread-safe via its internal Mutex.
unsafe impl Sync for NumaAllocator {}

impl Default for NumaAllocator {
    fn default() -> Self {
        Self::new()
    }
}

impl NumaAllocator {
    pub const fn new() -> Self {
        NumaAllocator {
            inner: Mutex::new(NumaAllocatorInner {
                active_nodes: 0x01, // node 0 active by default
                n_nodes: 1,
            }),
            enabled: AtomicBool::new(false),
        }
    }

    /// Initializes with active NUMA nodes (bitmask).
    pub fn init(&self, active_nodes_mask: u8) {
        let n = active_nodes_mask.count_ones() as usize;
        let mut inner = self.inner.lock();
        inner.active_nodes = active_nodes_mask;
        inner.n_nodes = n.min(NumaNode::MAX_NODES);
        drop(inner);
        self.enabled.store(true, Ordering::Release);
    }
}

/// Global NUMA-aware allocator.
pub static NUMA_ALLOCATOR: NumaAllocator = NumaAllocator::new();
