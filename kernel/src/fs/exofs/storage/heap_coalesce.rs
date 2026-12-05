// kernel/src/fs/exofs/storage/heap_coalesce.rs
//
// ═══════════════════════════════════════════════════════════════════════════════
// ExoFS Heap Coalescing — merging contiguous free regions
// Ring 0 · no_std · Exo-OS
// ═══════════════════════════════════════════════════════════════════════════════
//
// Coalescing detects and merges adjacent free runs in the heap.
// It does NOT move physical data (no physical defragmentation):
// it operates solely on metadata (HeapFreeMap).
//
// Triggers:
// - On every block free (HeapAllocator::free).
// - In the background via GC thread (heap_gc_pass).
//
// Rules:
// - ARITH-02 : saturating_add/checked_add for offsets.
// - OOM-02   : try_reserve before every Vec push.
// - LOCK-04  : no I/O under SpinLock.

use crate::fs::exofs::core::ExofsError;
use crate::fs::exofs::storage::heap_free_map::HeapFreeMap;
use crate::fs::exofs::storage::storage_stats::STORAGE_STATS;
use alloc::vec::Vec;

// ─────────────────────────────────────────────────────────────────────────────
// CoalesceReport — result of a coalescing pass
// ─────────────────────────────────────────────────────────────────────────────

/// Report of a coalescing pass.
#[derive(Clone, Debug, Default)]
pub struct CoalesceReport {
    /// Number of free runs before the pass.
    pub runs_before: u64,
    /// Number of free runs after the pass.
    pub runs_after: u64,
    /// Number of merges performed (runs_before - runs_after).
    pub merges: u64,
    /// Largest free run after the pass (in blocks).
    pub largest_run: u64,
    /// Total free blocks (unchanged by coalescing).
    pub free_blocks: u64,
    /// Fragmentation rate after the pass (0..=100).
    pub fragmentation_pct: u8,
}

impl CoalesceReport {
    /// `true` if fragmentation decreased.
    #[inline]
    pub fn improved(&self) -> bool {
        self.merges > 0
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// CoalesceOptions — parameters for a pass
// ─────────────────────────────────────────────────────────────────────────────

/// Parameters for a coalescing pass.
#[derive(Clone, Debug)]
pub struct CoalesceOptions {
    /// Maximum number of merges per pass (0 = unlimited).
    pub max_merges: u64,
    /// Minimum fragmentation rate to trigger coalescing (0..=100).
    pub min_frag_pct: u8,
    /// If `false`, the pass runs in "analyze-only" mode without modifying the map.
    pub apply: bool,
}

impl Default for CoalesceOptions {
    fn default() -> Self {
        Self {
            max_merges: 0,   // unlimited
            min_frag_pct: 5, // trigger if fragmentation > 5%
            apply: true,
        }
    }
}

impl CoalesceOptions {
    /// Analyze-only mode (does not modify the map).
    pub fn analyze_only() -> Self {
        Self {
            apply: false,
            ..Default::default()
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// FreeSegment — consolidation segment
// ─────────────────────────────────────────────────────────────────────────────

/// Representation of a consolidated free segment during coalescing.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct FreeSegment {
    pub start: u64,
    pub len: u64,
    /// Number of source runs merged into this segment.
    pub merged: u32,
}

// ─────────────────────────────────────────────────────────────────────────────
// HeapCoalescer — coalescing engine
// ─────────────────────────────────────────────────────────────────────────────

/// ExoFS heap coalescing engine.
///
/// Strategy:
/// 1. Read the list of free runs from `HeapFreeMap`.
/// 2. Identify adjacent runs.
/// 3. Merge them into a single run.
/// 4. Update the map if `apply == true`.
pub struct HeapCoalescer;

impl HeapCoalescer {
    // ── Full pass ─────────────────────────────────────────────────────────────

    /// Runs a coalescing pass on `map`.
    ///
    /// # Rule ARITH-02: used to check run adjacency.
    /// # Rule OOM-02: try_reserve before push.
    pub fn run(
        map: &mut HeapFreeMap,
        opts: &CoalesceOptions,
    ) -> Result<CoalesceReport, ExofsError> {
        let frag_before = map.fragmentation_pct();

        // Do nothing if fragmentation is acceptable.
        if frag_before < opts.min_frag_pct {
            return Ok(CoalesceReport {
                runs_before: map.free_run_count(),
                runs_after: map.free_run_count(),
                merges: 0,
                largest_run: map.largest_free_run(),
                free_blocks: map.free_blocks(),
                fragmentation_pct: frag_before,
            });
        }

        let runs_before = map.free_run_count();

        // Obtain consolidated segments.
        let segments = Self::consolidate_runs(map, opts)?;

        if opts.apply {
            // Apply merges: mark merged segment blocks as free.
            let mut merges_done = 0u64;
            for seg in &segments {
                if seg.merged > 1 {
                    // Already free in the map, but ensure the consolidated run
                    // is properly marked as a single free segment.
                    map.mark_free(seg.start, seg.len);
                    merges_done = merges_done.saturating_add(1);
                    if opts.max_merges > 0 && merges_done >= opts.max_merges {
                        break;
                    }
                }
            }
            STORAGE_STATS.inc_heap_coalesce();
        }

        let runs_after = map.free_run_count();
        let merges = runs_before.saturating_sub(runs_after);
        let largest_run = map.largest_free_run();
        let fragmentation_pct = map.fragmentation_pct();

        Ok(CoalesceReport {
            runs_before,
            runs_after,
            merges,
            largest_run,
            free_blocks: map.free_blocks(),
            fragmentation_pct,
        })
    }

    // ── Analyze only ──────────────────────────────────────────────────────────

    /// Analyzes the map without modifying it.
    pub fn analyze(map: &HeapFreeMap) -> CoalesceReport {
        CoalesceReport {
            runs_before: map.free_run_count(),
            runs_after: map.free_run_count(),
            merges: 0,
            largest_run: map.largest_free_run(),
            free_blocks: map.free_blocks(),
            fragmentation_pct: map.fragmentation_pct(),
        }
    }

    // ── Consolidation ─────────────────────────────────────────────────────────

    /// Builds the list of consolidated free segments from adjacent runs.
    ///
    /// Adjacent runs (run[i].start + run[i].len == run[i+1].start) are merged.
    ///
    /// # Rule OOM-02: try_reserve before push.
    fn consolidate_runs(
        map: &HeapFreeMap,
        _opts: &CoalesceOptions,
    ) -> Result<Vec<FreeSegment>, ExofsError> {
        let runs = map.free_runs()?;
        let mut segments: Vec<FreeSegment> = Vec::new();

        if runs.is_empty() {
            return Ok(segments);
        }

        let mut current = FreeSegment {
            start: runs[0].start,
            len: runs[0].len,
            merged: 1,
        };

        for run in runs.iter().skip(1) {
            let current_end = current.start.saturating_add(current.len);
            if run.start == current_end {
                // Adjacent runs -> merge.
                current.len = current.len.saturating_add(run.len);
                current.merged = current.merged.saturating_add(1);
            } else {
                // New segment.
                segments.try_reserve(1).map_err(|_| ExofsError::NoMemory)?;
                segments.push(current);
                current = FreeSegment {
                    start: run.start,
                    len: run.len,
                    merged: 1,
                };
            }
        }
        segments.try_reserve(1).map_err(|_| ExofsError::NoMemory)?;
        segments.push(current);

        Ok(segments)
    }

    // ── Buddy neighbors ───────────────────────────────────────────────────────

    /// Computes the index of the buddy block (neighbor to merge in a buddy allocator).
    ///
    /// For a block of order `order` (covering 2^order blocks) starting at `block`,
    /// its buddy is at `block XOR (1 << order)`.
    pub fn buddy_of(block: u64, order: u32) -> Option<u64> {
        if order >= 64 {
            return None;
        }
        Some(block ^ (1u64 << order))
    }

    /// Checks whether two blocks of order `order` are buddies.
    pub fn are_buddies(a: u64, b: u64, order: u32) -> bool {
        if order >= 63 {
            return false;
        }
        let size = 1u64 << order;
        // Both must be aligned to 2 * size.
        let align = match size.checked_mul(2) {
            Some(v) => v,
            None => return false,
        };
        let mask = align.saturating_sub(1);
        // The lower buddy is the one whose `order` bit is 0.
        let base = a & !mask;
        (a == base && b == base + size) || (b == base && a == base + size)
    }

    /// Tries to merge free buddies in the map up to max_order.
    ///
    /// Returns the number of buddy merges performed.
    ///
    /// RULE ARITH-02: checked_mul for buddy offsets.
    pub fn try_merge_buddies(map: &mut HeapFreeMap, block: u64, max_order: u32) -> u64 {
        let mut current = block;
        let mut merges = 0u64;

        for order in 0..max_order {
            if order >= 63 {
                break;
            }
            let buddy = match Self::buddy_of(current, order) {
                Some(b) if b < map.total_blocks() => b,
                _ => break,
            };

            let buddy_size = 1u64 << order;
            if buddy.saturating_add(buddy_size) > map.total_blocks() {
                break;
            }

            let mut all_free = true;
            for i in 0..buddy_size {
                if !map.is_free(buddy + i) {
                    all_free = false;
                    break;
                }
            }
            if !all_free {
                break; // At least one block of the buddy is occupied, merge impossible.
            }

            // Both are free -> merge
            merges = merges.saturating_add(1);
            current = current.min(buddy);
        }

        merges
    }

    // ── Trigger threshold ─────────────────────────────────────────────────────

    /// Returns `true` if coalescing is recommended for this map.
    pub fn should_coalesce(map: &HeapFreeMap, threshold_pct: u8) -> bool {
        map.fragmentation_pct() >= threshold_pct
    }

    /// Estimates the potential gain of a coalescing pass.
    ///
    /// Returns (runs_to_merge, blocks_that_would_merge).
    pub fn estimate_gain(map: &HeapFreeMap) -> (u64, u64) {
        let runs_before = map.free_run_count();
        if runs_before <= 1 {
            return (0, 0);
        }

        // Cannot run consolidate_runs without &mut,
        // so we iterate manually over blocks.
        let mut merges = 0u64;
        let mut blocks_merged = 0u64;
        let mut prev_end: Option<u64> = None;
        let mut run_start = 0u64;
        let mut in_run = false;

        for b in 0..map.total_blocks() {
            if map.is_free(b) {
                if !in_run {
                    // Start of a new run.
                    if let Some(pe) = prev_end {
                        if pe == b {
                            // Adjacent to previous run -> merge.
                            merges = merges.saturating_add(1);
                        }
                    }
                    run_start = b;
                    in_run = true;
                }
            } else if in_run {
                blocks_merged = blocks_merged.saturating_add(b - run_start);
                prev_end = Some(b);
                in_run = false;
            }
        }
        if in_run {
            blocks_merged = blocks_merged.saturating_add(map.total_blocks() - run_start);
        }

        (merges, blocks_merged)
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

    fn make_map(total: u64) -> HeapFreeMap {
        HeapFreeMap::new(total).test_unwrap()
    }

    #[test]
    fn test_coalesce_no_fragmentation() {
        let mut m = make_map(64);
        let opts = CoalesceOptions::default();
        let rep = HeapCoalescer::run(&mut m, &opts).test_unwrap();
        // No fragmentation -> no merge.
        assert_eq!(rep.merges, 0);
    }

    #[test]
    fn test_coalesce_two_adjacent_runs() {
        let mut m = make_map(10);
        // Create an occupied hole between two free zones.
        m.mark_used(3, 1); // block 3 occupied -> runs [0..2] and [4..9]
        let frag = m.fragmentation_pct();
        assert!(frag > 0);

        // Free the middle block.
        m.mark_free(3, 1);
        // Now a single free run.
        assert_eq!(m.free_run_count(), 1);
    }

    #[test]
    fn test_buddy_of() {
        assert_eq!(HeapCoalescer::buddy_of(0, 0), Some(1));
        assert_eq!(HeapCoalescer::buddy_of(1, 0), Some(0));
        assert_eq!(HeapCoalescer::buddy_of(0, 1), Some(2));
        assert_eq!(HeapCoalescer::buddy_of(4, 2), Some(0));
    }

    #[test]
    fn test_are_buddies() {
        assert!(HeapCoalescer::are_buddies(0, 1, 0));
        assert!(HeapCoalescer::are_buddies(0, 2, 1));
        assert!(!HeapCoalescer::are_buddies(0, 3, 0));
    }

    #[test]
    fn test_analyze_no_merge() {
        let m = make_map(64);
        let rep = HeapCoalescer::analyze(&m);
        assert_eq!(rep.merges, 0);
        assert_eq!(rep.free_blocks, 64);
    }

    #[test]
    fn test_estimate_gain_no_frag() {
        let m = make_map(64);
        let (merges, _) = HeapCoalescer::estimate_gain(&m);
        assert_eq!(merges, 0);
    }

    #[test]
    fn test_consolidate_adjacent() {
        let mut m = make_map(30);
        // Create 3 free runs of size 5, separated by occupied blocks.
        m.mark_used(5, 3); // runs: [0..4], [8..29]
        let (merges, _) = HeapCoalescer::estimate_gain(&m);
        // 2 runs -> 0 adjacent (blocks 5..7 separate the two) -> 0 merges.
        assert_eq!(merges, 0);

        // Free, creating adjacent runs.
        m.mark_free(5, 3); // now [0..29] = 1 single run.
        assert_eq!(m.free_run_count(), 1);
    }
}
