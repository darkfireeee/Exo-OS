// kernel/src/fs/exofs/storage/block_allocator.rs
//
// ═══════════════════════════════════════════════════════════════════════════════
// ExoFS Block Allocator — low-level interface for the object/blob writer
// Ring 0 · no_std · Exo-OS
// ═══════════════════════════════════════════════════════════════════════════════
//
// BlockAllocator is the low-level layer used by object_writer and
// blob_writer to obtain contiguously allocated disk extents before writing.
//
// It relies on ExofsHeap but exposes a simplified interface centered
// on extents and their lifecycle (alloc -> write -> commit).
//
// Rules:
// - ARITH-02 : checked_add/mul for ALL offset calculations.
// - LOCK-04  : SpinLock only for shared lists.
// - WRITE-02 : bytes_written verification is the caller's responsibility.

use crate::fs::exofs::core::{DiskOffset, ExofsError, ExofsResult};
use crate::fs::exofs::storage::heap_allocator::{AllocationPolicy, Extent, HeapAllocator};
use crate::fs::exofs::storage::storage_stats::STORAGE_STATS;
use crate::scheduler::sync::spinlock::SpinLock;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};

// ─────────────────────────────────────────────────────────────────────────────
// ExtentHandle — extent with lifecycle state
// ─────────────────────────────────────────────────────────────────────────────

/// State of an allocated extent.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum ExtentState {
    /// Allocated, not yet written.
    Reserved,
    /// Successfully written, data persisted.
    Committed,
    /// Freed (will be reclaimed by GC).
    Freed,
}

/// Extent with state tracking.
#[derive(Clone, Debug)]
pub struct ExtentHandle {
    pub extent: Extent,
    pub state: ExtentState,
    /// Number of bytes actually written in this extent.
    pub written: u64,
}

impl ExtentHandle {
    pub fn new(extent: Extent) -> Self {
        Self {
            extent,
            state: ExtentState::Reserved,
            written: 0,
        }
    }

    /// Marks the extent as committed.
    #[inline]
    pub fn commit(&mut self, bytes_written: u64) {
        self.written = bytes_written;
        self.state = ExtentState::Committed;
    }

    /// Marks the extent as freed.
    #[inline]
    pub fn free_it(&mut self) {
        self.state = ExtentState::Freed;
    }

    /// Extent utilization rate (0..=100).
    pub fn fill_pct(&self) -> u64 {
        if self.extent.size == 0 {
            return 0;
        }
        (self.written as u128 * 100 / self.extent.size as u128).min(100) as u64
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// BlockAllocRequest — parameters of an allocation request
// ─────────────────────────────────────────────────────────────────────────────

/// Parameters of a block allocation.
#[derive(Clone, Debug)]
pub struct BlockAllocRequest {
    /// Requested size in bytes (automatically rounded up to BLOCK_SIZE).
    pub size: u64,
    /// Allocation policy.
    pub policy: AllocationPolicy,
    /// Force alignment to this power of 2 (0 = no special alignment).
    pub align: u64,
}

impl Default for BlockAllocRequest {
    fn default() -> Self {
        Self {
            size: 0,
            policy: AllocationPolicy::NextFit,
            align: 0,
        }
    }
}

impl BlockAllocRequest {
    pub fn of_size(size: u64) -> Self {
        Self {
            size,
            ..Default::default()
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// BlockAllocatorState — internal state protected by SpinLock
// ─────────────────────────────────────────────────────────────────────────────

struct BlockAllocatorState {
    /// List of active extents (Reserved or Committed).
    handles: Vec<ExtentHandle>,
}

impl BlockAllocatorState {
    fn new() -> Self {
        Self {
            handles: Vec::new(),
        }
    }

    /// Appends a handle (OOM-02: try_reserve).
    fn push(&mut self, handle: ExtentHandle) -> ExofsResult<()> {
        self.handles
            .try_reserve(1)
            .map_err(|_| ExofsError::NoMemory)?;
        self.handles.push(handle);
        Ok(())
    }

    /// Removes and returns handles whose state is `Freed`.
    fn drain_freed(&mut self) -> Vec<Extent> {
        let mut freed = Vec::new();
        let mut i = 0;
        while i < self.handles.len() {
            if self.handles[i].state == ExtentState::Freed {
                freed.push(self.handles.swap_remove(i).extent);
            } else {
                i += 1;
            }
        }
        freed
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// BlockAllocator
// ─────────────────────────────────────────────────────────────────────────────

/// ExoFS block allocator.
///
/// Low-level interface for object_writer and blob_writer.
pub struct BlockAllocator {
    heap: HeapAllocator,
    state: SpinLock<BlockAllocatorState>,
    // ── Statistics ─────────────────────────────────────────────────────────
    n_allocs: AtomicU64,
    n_commits: AtomicU64,
    n_rollbacks: AtomicU64,
    bytes_commit: AtomicU64,
}

impl BlockAllocator {
    // ── Constructor ──────────────────────────────────────────────────────────

    /// Creates a block allocator.
    pub fn new(heap_start: u64, total_blocks: u64) -> ExofsResult<Self> {
        let heap = HeapAllocator::new(heap_start, total_blocks)?;
        Ok(Self {
            heap,
            state: SpinLock::new(BlockAllocatorState::new()),
            n_allocs: AtomicU64::new(0),
            n_commits: AtomicU64::new(0),
            n_rollbacks: AtomicU64::new(0),
            bytes_commit: AtomicU64::new(0),
        })
    }

    // ── Allocation ────────────────────────────────────────────────────────────

    /// Allocates an extent and returns an `ExtentHandle` in `Reserved` state.
    pub fn alloc_extent(&self, size: u64) -> ExofsResult<Extent> {
        let req = BlockAllocRequest::of_size(size);
        self.alloc_with_request(&req)
    }

    /// Allocates using an explicit request.
    pub fn alloc_with_request(&self, req: &BlockAllocRequest) -> ExofsResult<Extent> {
        if req.size == 0 {
            return Err(ExofsError::InvalidArgument);
        }

        // Allocate from the heap.
        let extent = self.heap.alloc_with_policy(req.size, req.policy)?;

        // Track in the list.
        let handle = ExtentHandle::new(extent);
        {
            let mut st = self.state.lock();
            st.push(handle)?;
        }

        self.n_allocs.fetch_add(1, Ordering::Relaxed);
        STORAGE_STATS.inc_heap_alloc(extent.size);

        Ok(extent)
    }

    // ── Commit ────────────────────────────────────────────────────────────────

    /// Marks an extent as committed (data written successfully).
    pub fn commit_extent(&self, offset: DiskOffset, bytes_written: u64) -> ExofsResult<()> {
        let mut st = self.state.lock();
        for h in st.handles.iter_mut() {
            if h.extent.offset == offset {
                if h.state == ExtentState::Reserved {
                    h.commit(bytes_written);
                    self.n_commits.fetch_add(1, Ordering::Relaxed);
                    self.bytes_commit
                        .fetch_add(bytes_written, Ordering::Relaxed);
                    return Ok(());
                } else {
                    return Err(ExofsError::InvalidArgument);
                }
            }
        }
        Err(ExofsError::NotFound)
    }

    // ── Rollback ─────────────────────────────────────────────────────────────

    /// Rolls back an allocation (frees the block without committing).
    pub fn rollback_extent(&self, offset: DiskOffset) -> ExofsResult<()> {
        let mut st = self.state.lock();
        let mut found_extent: Option<Extent> = None;

        for h in st.handles.iter_mut() {
            if h.extent.offset == offset && h.state == ExtentState::Reserved {
                found_extent = Some(h.extent);
                h.free_it();
                break;
            }
        }

        drop(st);

        if let Some(ext) = found_extent {
            self.heap.free_extent(ext)?;
            self.n_rollbacks.fetch_add(1, Ordering::Relaxed);
            STORAGE_STATS.inc_heap_free(ext.size);
            Ok(())
        } else {
            Err(ExofsError::NotFound)
        }
    }

    // ── Freeing ───────────────────────────────────────────────────────────────

    /// Frees a committed extent (when deleting a blob/object).
    pub fn free_committed(&self, offset: DiskOffset) -> ExofsResult<()> {
        let mut st = self.state.lock();
        let mut found: Option<Extent> = None;

        for h in st.handles.iter_mut() {
            if h.extent.offset == offset && h.state == ExtentState::Committed {
                found = Some(h.extent);
                h.free_it();
                break;
            }
        }

        // Clean up freed handles.
        let freed = st.drain_freed();
        drop(st);

        for ext in freed {
            let _ = self.heap.free_extent(ext);
        }

        if found.is_some() {
            Ok(())
        } else {
            Err(ExofsError::NotFound)
        }
    }

    // ── Periodic cleanup ──────────────────────────────────────────────────────

    /// Cleans up accumulated freed handles.
    pub fn gc_freed_handles(&self) -> ExofsResult<u64> {
        let freed = {
            let mut st = self.state.lock();
            st.drain_freed()
        };
        let count = freed.len() as u64;
        for ext in freed {
            let _ = self.heap.free_extent(ext);
            STORAGE_STATS.inc_heap_free(ext.size);
        }
        Ok(count)
    }

    // ── Queries ──────────────────────────────────────────────────────────────

    /// Free bytes in the heap.
    #[inline]
    pub fn free_bytes(&self) -> u64 {
        self.heap.free_bytes()
    }

    /// Total number of blocks.
    #[inline]
    pub fn total_blocks(&self) -> u64 {
        self.heap.total_blocks()
    }

    pub fn n_allocs(&self) -> u64 {
        self.n_allocs.load(Ordering::Relaxed)
    }
    pub fn n_commits(&self) -> u64 {
        self.n_commits.load(Ordering::Relaxed)
    }
    pub fn n_rollbacks(&self) -> u64 {
        self.n_rollbacks.load(Ordering::Relaxed)
    }
    pub fn bytes_committed(&self) -> u64 {
        self.bytes_commit.load(Ordering::Relaxed)
    }

    /// Number of active handles (Reserved or Committed).
    pub fn active_handles(&self) -> usize {
        self.state.lock().handles.len()
    }

    /// Heap fragmentation.
    pub fn fragmentation_pct(&self) -> u8 {
        self.heap.fragmentation_pct()
    }

    /// Heap usage percentage.
    pub fn usage_pct(&self) -> u64 {
        self.heap.usage_pct()
    }

    // ── Coalescing ────────────────────────────────────────────────────────────

    /// Forces a coalescing pass.
    pub fn coalesce(&self) -> ExofsResult<()> {
        self.heap.coalesce()
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Unit tests
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
use crate::fs::exofs::test_support::TestUnwrapExt;
#[cfg(test)]
mod tests {
    use super::*;

    const HEAP_START: u64 = 1024 * 1024;
    const N_BLOCKS: u64 = 512;

    fn make() -> BlockAllocator {
        BlockAllocator::new(HEAP_START, N_BLOCKS).test_unwrap()
    }

    #[test]
    fn test_alloc_commit() {
        let a = make();
        let ext = a.alloc_extent(4096).test_unwrap();
        a.commit_extent(ext.offset, 4096).test_unwrap();
        assert_eq!(a.n_commits(), 1);
    }

    #[test]
    fn test_alloc_rollback() {
        let a = make();
        let ext = a.alloc_extent(4096).test_unwrap();
        a.rollback_extent(ext.offset).test_unwrap();
        assert_eq!(a.n_rollbacks(), 1);
    }

    #[test]
    fn test_commit_not_found() {
        let a = make();
        let r = a.commit_extent(DiskOffset(0), 4096);
        assert!(r.is_err());
    }

    #[test]
    fn test_free_committed() {
        let a = make();
        let ext = a.alloc_extent(4096).test_unwrap();
        a.commit_extent(ext.offset, 4096).test_unwrap();
        a.free_committed(ext.offset).test_unwrap();
    }

    #[test]
    fn test_zero_size_fails() {
        let a = make();
        assert!(a.alloc_extent(0).is_err());
    }

    #[test]
    fn test_gc_freed() {
        let a = make();
        let ext = a.alloc_extent(4096).test_unwrap();
        a.commit_extent(ext.offset, 4096).test_unwrap();
        a.free_committed(ext.offset).test_unwrap();
        let freed = a.gc_freed_handles().test_unwrap();
        assert_eq!(freed, 0); // already drained during free
    }
}
