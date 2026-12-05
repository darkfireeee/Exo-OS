// kernel/src/fs/exofs/storage/heap.rs
//
// ═══════════════════════════════════════════════════════════════════════════════
// ExoFS Heap — unified facade for physical allocation in the disk heap
// Ring 0 · no_std · Exo-OS
// ═══════════════════════════════════════════════════════════════════════════════
//
// The heap is the volume's data region: [HEAP_START, heap_end).
// It holds ExoFS blobs and objects as contiguous extents.
//
// Architecture:
//   ExofsHeap
//   ├── HeapAllocator      <- manages free/allocated extents
//   └── HeapCoalescer      <- merges free regions (called periodically)
//
// Rules enforced:
// - ARITH-02  : checked_add for ALL offset calculations.
// - LOCK-04   : SpinLock only when needed, no I/O under lock.
// - ONDISK-03 : this module is strictly RAM-only.

use crate::fs::exofs::core::{DiskOffset, ExofsError, ExofsResult};
use crate::fs::exofs::storage::heap_allocator::{AllocationPolicy, Extent, HeapAllocator};
use crate::fs::exofs::storage::layout::{blocks_for_bytes, LayoutMap, BLOCK_SIZE};
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

// ─────────────────────────────────────────────────────────────────────────────
// HeapConfig — heap configuration
// ─────────────────────────────────────────────────────────────────────────────

/// Initial configuration of the ExoFS heap.
#[derive(Clone, Debug)]
pub struct HeapConfig {
    /// Heap start offset (bytes).
    pub heap_start_offset: u64,
    /// Heap end offset (bytes, exclusive).
    pub heap_end_offset: u64,
    /// Block size in bytes (always BLOCK_SIZE = 4096).
    pub block_size: u64,
    /// Default allocation policy.
    pub policy: AllocationPolicy,
    /// Fragmentation threshold to trigger automatic coalescing (%).
    pub auto_coalesce_threshold: u8,
}

impl HeapConfig {
    /// Builds configuration from the LayoutMap.
    pub fn from_layout(lm: &LayoutMap) -> ExofsResult<Self> {
        let heap_end = lm
            .heap_start
            .0
            .checked_add(lm.heap_len)
            .ok_or(ExofsError::OffsetOverflow)?;
        Ok(Self {
            heap_start_offset: lm.heap_start.0,
            heap_end_offset: heap_end,
            block_size: BLOCK_SIZE,
            policy: AllocationPolicy::NextFit,
            auto_coalesce_threshold: 15,
        })
    }

    /// Builds configuration from the disk size.
    pub fn from_disk_size(disk_size_bytes: u64) -> ExofsResult<Self> {
        let lm = LayoutMap::new(disk_size_bytes)?;
        Self::from_layout(&lm)
    }

    /// Number of blocks in the heap.
    pub fn total_blocks(&self) -> ExofsResult<u64> {
        let heap_len = self
            .heap_end_offset
            .checked_sub(self.heap_start_offset)
            .ok_or(ExofsError::OffsetOverflow)?;
        blocks_for_bytes(heap_len)
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// HeapStats — heap statistics
// ─────────────────────────────────────────────────────────────────────────────

/// Snapshot of heap statistics.
#[derive(Clone, Debug, Default)]
pub struct HeapStats {
    pub total_bytes: u64,
    pub free_bytes: u64,
    pub used_bytes: u64,
    pub total_blocks: u64,
    pub free_blocks: u64,
    pub used_blocks: u64,
    pub fragmentation: u8,
    pub largest_free: u64,
    pub n_allocs: u64,
    pub n_frees: u64,
    pub n_failures: u64,
    pub usage_pct: u64,
}

// ─────────────────────────────────────────────────────────────────────────────
// ExofsHeap — main facade
// ─────────────────────────────────────────────────────────────────────────────

/// ExoFS disk heap manager.
///
/// Provides physical extent allocation and freeing operations.
pub struct ExofsHeap {
    allocator: HeapAllocator,
    config: HeapConfig,
    /// Automatic coalescing enabled.
    auto_coalesce: AtomicBool,
    /// Number of frees since the last coalescing pass.
    frees_since_gc: AtomicU64,
    /// Threshold to trigger automatic coalescing.
    coalesce_threshold: u64,
}

impl ExofsHeap {
    // ── Constructors ──────────────────────────────────────────────────────────

    /// Creates a heap from the disk size.
    pub fn new(disk_size_bytes: u64) -> ExofsResult<Self> {
        let config = HeapConfig::from_disk_size(disk_size_bytes)?;
        Self::from_config(config)
    }

    /// Creates a heap from an explicit configuration.
    pub fn from_config(config: HeapConfig) -> ExofsResult<Self> {
        let total_blocks = config.total_blocks()?;
        let allocator =
            HeapAllocator::new_with_policy(config.heap_start_offset, total_blocks, config.policy)?;
        Ok(Self {
            allocator,
            config,
            auto_coalesce: AtomicBool::new(true),
            frees_since_gc: AtomicU64::new(0),
            coalesce_threshold: 64, // trigger after 64 frees
        })
    }

    // ── Allocation ────────────────────────────────────────────────────────────

    /// Allocates `size` bytes in the heap (rounded up to BLOCK_SIZE).
    ///
    /// # Rule ARITH-02: delegated to HeapAllocator.
    #[inline]
    pub fn alloc(&self, size: u64) -> ExofsResult<Extent> {
        self.allocator.alloc(size)
    }

    /// Allocates using an explicit policy.
    #[inline]
    pub fn alloc_with_policy(&self, size: u64, policy: AllocationPolicy) -> ExofsResult<Extent> {
        self.allocator.alloc_with_policy(size, policy)
    }

    /// Allocates a fixed number of blocks.
    ///
    /// # Rule ARITH-02: checked_mul for n_blocks * BLOCK_SIZE.
    pub fn alloc_blocks(&self, n_blocks: u64) -> ExofsResult<Extent> {
        let size = n_blocks
            .checked_mul(BLOCK_SIZE)
            .ok_or(ExofsError::OffsetOverflow)?;
        self.allocator.alloc(size)
    }

    // ── Freeing ───────────────────────────────────────────────────────────────

    /// Frees an extent.
    pub fn free(&self, extent: Extent) -> ExofsResult<()> {
        self.allocator.free_extent(extent)?;
        // Counter for automatic coalescing.
        let frees = self.frees_since_gc.fetch_add(1, Ordering::Relaxed) + 1;
        if self.auto_coalesce.load(Ordering::Relaxed) && frees >= self.coalesce_threshold {
            self.frees_since_gc.store(0, Ordering::Relaxed);
            let _ = self.allocator.coalesce();
        }
        Ok(())
    }

    // ── Coalescing ────────────────────────────────────────────────────────────

    /// Triggers a manual coalescing pass.
    pub fn coalesce(&self) -> ExofsResult<()> {
        self.allocator.coalesce()
    }

    /// Enables or disables automatic coalescing.
    #[inline]
    pub fn set_auto_coalesce(&self, enabled: bool) {
        self.auto_coalesce.store(enabled, Ordering::Relaxed);
    }

    // ── Queries ──────────────────────────────────────────────────────────────

    /// Free bytes in the heap.
    #[inline]
    pub fn free_bytes(&self) -> u64 {
        self.allocator.free_bytes()
    }

    /// Allocated bytes in the heap.
    #[inline]
    pub fn allocated_bytes(&self) -> u64 {
        self.allocator.allocated_bytes()
    }

    /// Total heap size in bytes.
    pub fn total_bytes(&self) -> u64 {
        self.config
            .total_blocks()
            .map(|b| b * BLOCK_SIZE)
            .unwrap_or(0)
    }

    /// Total number of blocks.
    #[inline]
    pub fn total_blocks(&self) -> u64 {
        self.allocator.total_blocks()
    }

    /// Heap start offset.
    #[inline]
    pub fn heap_start(&self) -> DiskOffset {
        DiskOffset(self.config.heap_start_offset)
    }

    /// Usage percentage (0..=100).
    pub fn usage_pct(&self) -> u64 {
        self.allocator.usage_pct()
    }

    /// Fragmentation percentage (0..=100).
    pub fn fragmentation_pct(&self) -> u8 {
        self.allocator.fragmentation_pct()
    }

    /// Largest available free extent, in bytes.
    pub fn largest_free_extent(&self) -> u64 {
        self.allocator.largest_free_extent()
    }

    /// Returns complete heap statistics.
    pub fn stats(&self) -> HeapStats {
        let total_blocks = self.total_blocks();
        let free_bytes = self.free_bytes();
        let total_bytes = self.total_bytes();
        let used_bytes = total_bytes.saturating_sub(free_bytes);
        let free_blocks = free_bytes / BLOCK_SIZE;
        let used_blocks = total_blocks.saturating_sub(free_blocks);
        let usage_pct = self.usage_pct();

        HeapStats {
            total_bytes,
            free_bytes,
            used_bytes,
            total_blocks,
            free_blocks,
            used_blocks,
            fragmentation: self.fragmentation_pct(),
            largest_free: self.largest_free_extent(),
            n_allocs: self.allocator.n_allocs(),
            n_frees: self.allocator.n_frees(),
            n_failures: self.allocator.n_failures(),
            usage_pct,
        }
    }

    // ── Extent validation ─────────────────────────────────────────────────────

    /// Verifies that an extent is within the heap bounds.
    pub fn extent_in_bounds(&self, extent: &Extent) -> bool {
        let start = extent.offset.0;
        let end = match start.checked_add(extent.size) {
            Some(e) => e,
            None => return false,
        };
        start >= self.config.heap_start_offset && end <= self.config.heap_end_offset
    }

    // ── Formatting ────────────────────────────────────────────────────────────

    /// Resets all blocks to free (formatting).
    pub fn format(&self) -> ExofsResult<()> {
        self.allocator.reset_all_free()?;
        self.frees_since_gc.store(0, Ordering::Relaxed);
        Ok(())
    }

    /// Reserves a block range (fixed metadata).
    ///
    /// # Rule ARITH-02: checked_sub to compute the block number.
    pub fn reserve_range(&self, start_offset: DiskOffset, size: u64) -> ExofsResult<()> {
        if start_offset.0 < self.config.heap_start_offset {
            return Err(ExofsError::InvalidArgument);
        }
        let rel = start_offset
            .0
            .checked_sub(self.config.heap_start_offset)
            .ok_or(ExofsError::OffsetOverflow)?;
        let block_start = rel / BLOCK_SIZE;
        let n_blocks = size / BLOCK_SIZE;
        self.allocator.reserve_range(block_start, n_blocks);
        Ok(())
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// High-level utility functions
// ─────────────────────────────────────────────────────────────────────────────

/// Computes the minimum size required to store `n_blobs` blobs of `blob_size` bytes each.
///
/// # Rule ARITH-02: checked_mul + checked_add.
pub fn required_heap_size(n_blobs: u64, blob_size: u64, overhead_pct: u64) -> ExofsResult<u64> {
    let data_size = n_blobs
        .checked_mul(blob_size)
        .ok_or(ExofsError::OffsetOverflow)?;

    // Overhead = data * overhead_pct / 100.
    let overhead = (data_size as u128 * overhead_pct as u128 / 100) as u64;

    data_size
        .checked_add(overhead)
        .ok_or(ExofsError::OffsetOverflow)
}

/// Checks whether the heap has enough space for `size` bytes.
///
/// Returns `Ok(())` if space is sufficient, `Err(NoSpace)` otherwise.
#[inline]
pub fn check_heap_space(heap: &ExofsHeap, size: u64) -> ExofsResult<()> {
    if heap.free_bytes() >= size {
        Ok(())
    } else {
        Err(ExofsError::NoSpace)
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
    use crate::fs::exofs::storage::layout::HEAP_START_OFFSET;

    const DISK_SIZE: u64 = 64 * 1024 * 1024; // 64 MB

    fn make_heap() -> ExofsHeap {
        ExofsHeap::new(DISK_SIZE).test_unwrap()
    }

    #[test]
    fn test_new_heap() {
        let h = make_heap();
        assert!(h.total_bytes() > 0);
        assert_eq!(h.free_bytes(), h.total_bytes());
    }

    #[test]
    fn test_alloc_and_free() {
        let h = make_heap();
        let ext = h.alloc(8192).test_unwrap();
        assert_eq!(ext.size, 8192);
        assert!(h.extent_in_bounds(&ext));
        h.free(ext).test_unwrap();
        assert_eq!(h.free_bytes(), h.total_bytes());
    }

    #[test]
    fn test_alloc_blocks() {
        let h = make_heap();
        let ext = h.alloc_blocks(3).test_unwrap();
        assert_eq!(ext.size, 3 * BLOCK_SIZE);
    }

    #[test]
    fn test_heap_start_offset() {
        let h = make_heap();
        assert_eq!(h.heap_start().0, HEAP_START_OFFSET);
    }

    #[test]
    fn test_stats() {
        let h = make_heap();
        let s = h.stats();
        assert_eq!(s.free_bytes, s.total_bytes);
        assert_eq!(s.used_bytes, 0);
    }

    #[test]
    fn test_check_heap_space() {
        let h = make_heap();
        assert!(check_heap_space(&h, 4096).is_ok());
        assert!(check_heap_space(&h, u64::MAX).is_err());
    }

    #[test]
    fn test_required_heap_size() {
        // 100 blobs × 4096 bytes + 10% overhead = 100 × 4096 × 1.1 = 450560.
        let s = required_heap_size(100, 4096, 10).test_unwrap();
        assert_eq!(s, 100 * 4096 + (100 * 4096 / 10));
    }

    #[test]
    fn test_extent_out_of_bounds() {
        let h = make_heap();
        let bad = Extent {
            offset: DiskOffset(0),
            size: 4096,
        };
        assert!(!h.extent_in_bounds(&bad));
    }
}
