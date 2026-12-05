// kernel/src/fs/exofs/storage/heap_allocator.rs
//
// ═══════════════════════════════════════════════════════════════════════════════
// ExoFS Heap Allocator — physical extent management in the heap
// Ring 0 · no_std · Exo-OS
// ═══════════════════════════════════════════════════════════════════════════════
//
// The allocator manages disk space in the heap region [HEAP_START, heap_end).
// It uses a HeapFreeMap (bitmap) to track free blocks and
// implements a first-fit algorithm with coalescing.
//
// Rules enforced:
// - ARITH-02 : checked_add/checked_mul for ALL offset calculations.
// - OOM-02   : (not applicable here, internal state in HeapFreeMap).
// - LOCK-04  : lightweight SpinLock — no I/O while holding it.

use crate::fs::exofs::core::{DiskOffset, ExofsError, ExofsResult};
use crate::fs::exofs::storage::heap_coalesce::{CoalesceOptions, HeapCoalescer};
use crate::fs::exofs::storage::heap_free_map::HeapFreeMap;
use crate::fs::exofs::storage::layout::BLOCK_SIZE;
use crate::fs::exofs::storage::storage_stats::STORAGE_STATS;
use crate::scheduler::sync::spinlock::SpinLock;
use core::sync::atomic::{AtomicU64, Ordering};

// ─────────────────────────────────────────────────────────────────────────────
// Extent — description of an allocated block range
// ─────────────────────────────────────────────────────────────────────────────

/// Extent allocated on disk.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct Extent {
    /// Start offset (in bytes from the start of the disk).
    pub offset: DiskOffset,
    /// Allocated size in bytes (multiple of BLOCK_SIZE).
    pub size: u64,
}

impl Extent {
    /// End offset (exclusive).
    #[inline]
    pub fn end(&self) -> ExofsResult<DiskOffset> {
        self.offset
            .0
            .checked_add(self.size)
            .ok_or(ExofsError::OffsetOverflow)
            .map(DiskOffset)
    }

    /// Number of 4 KB blocks in this extent.
    #[inline]
    pub fn block_count(&self) -> u64 {
        self.size / BLOCK_SIZE
    }

    /// Checks whether this extent is valid (size > 0, BLOCK_SIZE aligned).
    pub fn is_valid(&self) -> bool {
        self.size > 0 && self.size % BLOCK_SIZE == 0
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// AllocationPolicy — allocation strategy
// ─────────────────────────────────────────────────────────────────────────────

/// Free-block search strategy.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum AllocationPolicy {
    /// First-fit from the start of the map.
    FirstFit,
    /// First-fit from the hint (position of the last allocation).
    NextFit,
    /// Best-fit (free run closest to the requested size).
    BestFit,
}

impl Default for AllocationPolicy {
    fn default() -> Self {
        AllocationPolicy::NextFit
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// HeapAllocatorState — mutable state under SpinLock
// ─────────────────────────────────────────────────────────────────────────────

struct HeapAllocatorState {
    free_map: HeapFreeMap,
    /// Last allocated block (hint for NextFit).
    last_alloc: u64,
    /// Allocation counter since the last coalescing pass.
    allocs_since_coalesce: u64,
}

impl HeapAllocatorState {
    fn new(total_blocks: u64) -> Result<Self, ExofsError> {
        Ok(Self {
            free_map: HeapFreeMap::new(total_blocks)?,
            last_alloc: 0,
            allocs_since_coalesce: 0,
        })
    }

    /// Searches for `n_blocks` contiguous free blocks according to the policy.
    fn find_blocks(&mut self, n_blocks: u64, policy: AllocationPolicy) -> Option<u64> {
        match policy {
            AllocationPolicy::FirstFit => self.free_map.find_free_run(n_blocks),
            AllocationPolicy::NextFit => {
                self.free_map.find_free_run_hint(n_blocks, self.last_alloc)
            }
            AllocationPolicy::BestFit => self.best_fit(n_blocks),
        }
    }

    /// Best-fit: finds the smallest free run >= n_blocks.
    fn best_fit(&self, n_blocks: u64) -> Option<u64> {
        let runs = self.free_map.free_runs().ok()?;
        let mut best_start: Option<u64> = None;
        let mut best_len: u64 = u64::MAX;

        for run in &runs {
            if run.len >= n_blocks && run.len < best_len {
                best_len = run.len;
                best_start = Some(run.start);
            }
        }
        best_start
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// HeapAllocator — main allocator
// ─────────────────────────────────────────────────────────────────────────────

/// Physical block allocator in the ExoFS heap.
///
/// Thread-safe via `SpinLock`.
pub struct HeapAllocator {
    state: SpinLock<HeapAllocatorState>,
    /// Heap start offset in bytes (to convert block -> DiskOffset).
    heap_start: u64,
    /// Block size in bytes (always BLOCK_SIZE = 4096).
    block_size: u64,
    /// Default allocation policy.
    policy: AllocationPolicy,
    /// Total number of blocks.
    total_blocks: u64,
    // ── Atomic statistics ───────────────────────────────────────────────────
    n_allocs: AtomicU64,
    n_frees: AtomicU64,
    n_failures: AtomicU64,
    bytes_alloc: AtomicU64,
}

impl HeapAllocator {
    // ── Constructor ──────────────────────────────────────────────────────────

    /// Creates an allocator for a heap of `total_blocks` blocks, starting at `heap_start`.
    pub fn new(heap_start: u64, total_blocks: u64) -> Result<Self, ExofsError> {
        let state = HeapAllocatorState::new(total_blocks)?;
        Ok(Self {
            state: SpinLock::new(state),
            heap_start,
            block_size: BLOCK_SIZE,
            policy: AllocationPolicy::NextFit,
            total_blocks,
            n_allocs: AtomicU64::new(0),
            n_frees: AtomicU64::new(0),
            n_failures: AtomicU64::new(0),
            bytes_alloc: AtomicU64::new(0),
        })
    }

    /// Creates an allocator with an explicit policy.
    pub fn new_with_policy(
        heap_start: u64,
        total_blocks: u64,
        policy: AllocationPolicy,
    ) -> Result<Self, ExofsError> {
        let mut alloc = Self::new(heap_start, total_blocks)?;
        alloc.policy = policy;
        Ok(alloc)
    }

    // ── Allocation ────────────────────────────────────────────────────────────

    /// Allocates `size` bytes — rounds up to a multiple of BLOCK_SIZE.
    ///
    /// # Rule ARITH-02: checked_add/checked_mul for all calculations.
    pub fn alloc(&self, size: u64) -> ExofsResult<Extent> {
        self.alloc_with_policy(size, self.policy)
    }

    /// Allocates using an explicit policy.
    pub fn alloc_with_policy(&self, size: u64, policy: AllocationPolicy) -> ExofsResult<Extent> {
        if size == 0 {
            return Err(ExofsError::InvalidArgument);
        }

        // Round up to a multiple of block_size.
        let alloc_size = round_up_blocks(size, self.block_size)?;

        // Number of blocks needed.
        let n_blocks = alloc_size / self.block_size;

        let mut state = self.state.lock();

        // Trigger coalescing if needed.
        if HeapCoalescer::should_coalesce(&state.free_map, 15) {
            let opts = CoalesceOptions {
                apply: true,
                ..Default::default()
            };
            let _ = HeapCoalescer::run(&mut state.free_map, &opts);
        }

        // Search for free blocks.
        let block_start = match state.find_blocks(n_blocks, policy) {
            Some(b) => b,
            None => {
                drop(state);
                self.n_failures.fetch_add(1, Ordering::Relaxed);
                STORAGE_STATS.inc_heap_alloc_failure();
                return Err(ExofsError::NoSpace);
            }
        };

        // Mark as used.
        state.free_map.mark_used(block_start, n_blocks);
        state.last_alloc = block_start.saturating_add(n_blocks);
        state.allocs_since_coalesce = state.allocs_since_coalesce.saturating_add(1);

        drop(state);

        // Compute disk offset.
        // RULE ARITH-02: checked_mul for block -> byte.
        let block_offset = block_start
            .checked_mul(self.block_size)
            .ok_or(ExofsError::OffsetOverflow)?;
        let disk_offset = self
            .heap_start
            .checked_add(block_offset)
            .ok_or(ExofsError::OffsetOverflow)
            .map(DiskOffset)?;

        self.n_allocs.fetch_add(1, Ordering::Relaxed);
        self.bytes_alloc.fetch_add(alloc_size, Ordering::Relaxed);
        STORAGE_STATS.inc_heap_alloc(alloc_size);

        Ok(Extent {
            offset: disk_offset,
            size: alloc_size,
        })
    }

    // ── Freeing ───────────────────────────────────────────────────────────────

    /// Frees a previously allocated extent.
    ///
    /// # Rule ARITH-02: checked_sub to compute the block number.
    pub fn free_extent(&self, extent: Extent) -> ExofsResult<()> {
        if !extent.is_valid() {
            return Err(ExofsError::InvalidArgument);
        }

        // Offset must be within the heap.
        if extent.offset.0 < self.heap_start {
            return Err(ExofsError::InvalidArgument);
        }

        // Compute the block number relative to the heap.
        let rel_offset = extent
            .offset
            .0
            .checked_sub(self.heap_start)
            .ok_or(ExofsError::OffsetOverflow)?;

        if rel_offset % self.block_size != 0 {
            return Err(ExofsError::InvalidArgument);
        }

        let block_start = rel_offset / self.block_size;
        let n_blocks = extent.size / self.block_size;

        if block_start.saturating_add(n_blocks) > self.total_blocks {
            return Err(ExofsError::InvalidArgument);
        }

        {
            let mut state = self.state.lock();
            state.free_map.mark_free(block_start, n_blocks);
            if block_start < state.last_alloc {
                state.last_alloc = block_start;
            }

            // Attempt buddy merge.
            let _ = HeapCoalescer::try_merge_buddies(
                &mut state.free_map,
                block_start,
                14, // MAX_BUDDY_ORDER
            );
        }

        self.n_frees.fetch_add(1, Ordering::Relaxed);
        self.bytes_alloc.fetch_sub(
            self.bytes_alloc.load(Ordering::Relaxed).min(extent.size),
            Ordering::Relaxed,
        );
        STORAGE_STATS.inc_heap_free(extent.size);

        Ok(())
    }

    // ── Queries ──────────────────────────────────────────────────────────────

    /// Free bytes in the heap.
    pub fn free_bytes(&self) -> u64 {
        let state = self.state.lock();
        state.free_map.free_blocks() * self.block_size
    }

    /// Allocated bytes (approximate — based on atomic counter).
    pub fn allocated_bytes(&self) -> u64 {
        self.bytes_alloc.load(Ordering::Relaxed)
    }

    /// Total number of blocks.
    #[inline]
    pub fn total_blocks(&self) -> u64 {
        self.total_blocks
    }

    /// Block size in bytes.
    #[inline]
    pub fn block_size(&self) -> u64 {
        self.block_size
    }

    /// Number of successful allocations since mount.
    pub fn n_allocs(&self) -> u64 {
        self.n_allocs.load(Ordering::Relaxed)
    }

    /// Number of frees since mount.
    pub fn n_frees(&self) -> u64 {
        self.n_frees.load(Ordering::Relaxed)
    }

    /// Number of allocation failures (insufficient space).
    pub fn n_failures(&self) -> u64 {
        self.n_failures.load(Ordering::Relaxed)
    }

    /// Usage percentage (0..=100).
    pub fn usage_pct(&self) -> u64 {
        let state = self.state.lock();
        state.free_map.used_pct()
    }

    /// Fragmentation percentage (0..=100).
    pub fn fragmentation_pct(&self) -> u8 {
        let state = self.state.lock();
        state.free_map.fragmentation_pct()
    }

    /// Largest available free run, in bytes.
    pub fn largest_free_extent(&self) -> u64 {
        let state = self.state.lock();
        state.free_map.largest_free_run() * self.block_size
    }

    // ── Manual coalescing ─────────────────────────────────────────────────────

    /// Forces a coalescing pass.
    pub fn coalesce(&self) -> ExofsResult<()> {
        let opts = CoalesceOptions {
            apply: true,
            ..Default::default()
        };
        let mut state = self.state.lock();
        HeapCoalescer::run(&mut state.free_map, &opts).map(|_| ())
    }

    // ── Reset ─────────────────────────────────────────────────────────────────

    /// Frees all space (used during formatting).
    pub fn reset_all_free(&self) -> ExofsResult<()> {
        let mut state = self.state.lock();
        *state = HeapAllocatorState::new(self.total_blocks)?;
        self.n_allocs.store(0, Ordering::Relaxed);
        self.n_frees.store(0, Ordering::Relaxed);
        self.n_failures.store(0, Ordering::Relaxed);
        self.bytes_alloc.store(0, Ordering::Relaxed);
        Ok(())
    }

    /// Pre-reserves a range of blocks (used for fixed metadata).
    pub fn reserve_range(&self, start_block: u64, n_blocks: u64) {
        let mut state = self.state.lock();
        state.free_map.mark_used(start_block, n_blocks);
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Utilities
// ─────────────────────────────────────────────────────────────────────────────

/// Rounds `size` up to a multiple of `block_size`.
///
/// # Rule ARITH-02: checked_add.
#[inline]
fn round_up_blocks(size: u64, block_size: u64) -> ExofsResult<u64> {
    let mask = block_size
        .checked_sub(1)
        .ok_or(ExofsError::OffsetOverflow)?;
    size.checked_add(mask)
        .ok_or(ExofsError::OffsetOverflow)
        .map(|v| v & !mask)
}

// ─────────────────────────────────────────────────────────────────────────────
// Unit tests
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
use crate::fs::exofs::test_support::TestUnwrapExt;
#[cfg(test)]
mod tests {
    use super::*;

    const HEAP_START: u64 = 1024 * 1024; // 1 MB
    const N_BLOCKS: u64 = 1024; // 4 MB heap

    fn make_allocator() -> HeapAllocator {
        HeapAllocator::new(HEAP_START, N_BLOCKS).test_unwrap()
    }

    #[test]
    fn test_alloc_basic() {
        let a = make_allocator();
        let ext = a.alloc(4096).test_unwrap();
        assert_eq!(ext.offset.0, HEAP_START);
        assert_eq!(ext.size, 4096);
        assert_eq!(a.n_allocs(), 1);
    }

    #[test]
    fn test_alloc_rounds_up() {
        let a = make_allocator();
        let ext = a.alloc(1).test_unwrap();
        assert_eq!(ext.size, 4096); // rounded up to BLOCK_SIZE
    }

    #[test]
    fn test_alloc_and_free() {
        let a = make_allocator();
        let ext = a.alloc(4096).test_unwrap();
        a.free_extent(ext).test_unwrap();
        assert_eq!(a.n_frees(), 1);
        // Reallocate the same region.
        let ext2 = a.alloc(4096).test_unwrap();
        assert_eq!(ext2.offset.0, HEAP_START);
    }

    #[test]
    fn test_alloc_out_of_space() {
        let a = HeapAllocator::new(HEAP_START, 2).test_unwrap();
        let _e1 = a.alloc(4096).test_unwrap();
        let _e2 = a.alloc(4096).test_unwrap();
        assert!(a.alloc(4096).is_err());
        assert_eq!(a.n_failures(), 1);
    }

    #[test]
    fn test_free_bytes() {
        let a = make_allocator();
        let init_free = a.free_bytes();
        let _e = a.alloc(4096 * 10).test_unwrap();
        assert!(a.free_bytes() < init_free);
    }

    #[test]
    fn test_alloc_zero_fails() {
        let a = make_allocator();
        assert!(a.alloc(0).is_err());
    }
}
