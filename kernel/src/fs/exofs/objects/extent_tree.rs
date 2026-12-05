// SPDX-License-Identifier: GPL-3.0
// ExoFS — extent_tree.rs
// Object extent tree: logical → physical mapping.
// Rules:
//   ARITH-02  : checked_add / saturating_* for all offset arithmetic
//   OOM-02    : try_reserve(1) before any push
//   RECUR-01  : iterative only, never recursive

use alloc::vec::Vec;
use core::fmt;

use crate::fs::exofs::core::{ExofsError, ExofsResult};
use crate::fs::exofs::objects::extent::{ObjectExtent, ObjectExtentDisk};

// ── Constants ──────────────────────────────────────────────────────────────────

/// Maximum number of extents stored inline (without heap allocation).
pub const INLINE_EXTENT_COUNT: usize = 8;

/// Maximum total number of extents per object (safety limit).
pub const EXTENT_MAX_COUNT: usize = 65536;

// ── ExtentTree ─────────────────────────────────────────────────────────────────

/// Extent tree of a `LogicalObject`.
///
/// Optimized for the common case (≤ 8 extents) with inline storage avoiding
/// any heap allocation. Once the 9th extent is added, entries spill into a
/// heap `Vec`.
///
/// Maintained invariant: extents are always sorted by ascending `logical_offset`
/// and do not overlap.
pub struct ExtentTree {
    /// Inline extents (slots initialized to `None` = free).
    inline_extents: [Option<ObjectExtent>; INLINE_EXTENT_COUNT],
    /// Additional extents beyond `INLINE_EXTENT_COUNT`.
    spill: Vec<ObjectExtent>,
    /// Total number of extents (inline + spill).
    count: usize,
    /// Statistics.
    pub stats: ExtentTreeStats,
}

impl ExtentTree {
    // ── Constructors ─────────────────────────────────────────────────────────

    /// Creates an empty `ExtentTree`.
    pub fn new() -> Self {
        Self {
            inline_extents: [None; INLINE_EXTENT_COUNT],
            spill: Vec::new(),
            count: 0,
            stats: ExtentTreeStats::new(),
        }
    }

    // ── Insertion ─────────────────────────────────────────────────────────────

    /// Inserts an extent while keeping entries sorted by `logical_offset`.
    ///
    /// Rule OOM-02: `try_reserve(1)` before any `push` into `spill`.
    ///
    /// Returns `ExofsError::InvalidArgument` if the extent is invalid or
    /// overlaps an existing extent.
    pub fn insert(&mut self, extent: ObjectExtent) -> ExofsResult<()> {
        extent.validate()?;
        // Check for overlaps (iterative — RECUR-01).
        for e in self.iter() {
            if e.overlaps_logical(&extent) {
                return Err(ExofsError::InvalidArgument);
            }
        }
        if self.count >= EXTENT_MAX_COUNT {
            return Err(ExofsError::NoSpace);
        }

        if self.count < INLINE_EXTENT_COUNT {
            // Find insertion position to keep sorted order.
            let pos = self.find_inline_insert_pos(extent.logical_offset);
            self.inline_shift_right(pos);
            self.inline_extents[pos] = Some(extent);
        } else {
            // Spill to the heap Vec.
            self.spill
                .try_reserve(1)
                .map_err(|_| ExofsError::NoMemory)?;
            // Find position in vec to keep sorted order.
            let pos = self.find_spill_insert_pos(extent.logical_offset);
            self.spill.insert(pos, extent);
        }
        // ARITH-02: saturating_add (count is bounded by EXTENT_MAX_COUNT).
        self.count = self.count.saturating_add(1);
        self.stats.insert_count = self.stats.insert_count.saturating_add(1);
        Ok(())
    }

    /// Alias for `insert` (compatibility with earlier code).
    #[inline]
    pub fn push(&mut self, extent: ObjectExtent) -> ExofsResult<()> {
        self.insert(extent)
    }

    // ── Removal ───────────────────────────────────────────────────────────────

    /// Removes the extent covering logical offset `offset`.
    ///
    /// Returns the removed extent, or `ExofsError::NotFound` if none exists.
    pub fn remove_at_offset(&mut self, offset: u64) -> ExofsResult<ObjectExtent> {
        // Search in inline.
        for i in 0..self.count.min(INLINE_EXTENT_COUNT) {
            if let Some(ref e) = self.inline_extents[i] {
                if e.contains_offset(offset) {
                    let removed = e.clone();
                    self.inline_shift_left(i);
                    self.count = self.count.saturating_sub(1);
                    self.stats.remove_count = self.stats.remove_count.saturating_add(1);
                    return Ok(removed);
                }
            }
        }
        // Search in spill.
        for i in 0..self.spill.len() {
            if self.spill[i].contains_offset(offset) {
                let removed = self.spill.remove(i);
                self.count = self.count.saturating_sub(1);
                self.stats.remove_count = self.stats.remove_count.saturating_add(1);
                return Ok(removed);
            }
        }
        Err(ExofsError::NotFound)
    }

    // ── Lookup ────────────────────────────────────────────────────────────────

    /// Returns a reference to the extent covering logical offset `offset`.
    ///
    /// Returns `None` if no extent covers this offset (hole).
    pub fn find_extent_for_offset(&self, offset: u64) -> Option<&ObjectExtent> {
        self.stats
            .lookup_count
            .set(self.stats.lookup_count.get().saturating_add(1));
        for e in self.iter() {
            if e.contains_offset(offset) {
                self.stats
                    .lookup_hit
                    .set(self.stats.lookup_hit.get().saturating_add(1));
                return Some(e);
            }
        }
        None
    }

    /// Returns a mutable reference to the extent covering `offset`.
    pub fn find_extent_for_offset_mut(&mut self, offset: u64) -> Option<&mut ObjectExtent> {
        // Search in inline.
        for i in 0..self.count.min(INLINE_EXTENT_COUNT) {
            if let Some(ref e) = self.inline_extents[i] {
                if e.contains_offset(offset) {
                    return self.inline_extents[i].as_mut();
                }
            }
        }
        // Search in spill.
        for e in &mut self.spill {
            if e.contains_offset(offset) {
                return Some(e);
            }
        }
        None
    }

    // ── Iteration ─────────────────────────────────────────────────────────────

    /// Iterates over all extents sorted by ascending `logical_offset`.
    pub fn iter(&self) -> impl Iterator<Item = &ObjectExtent> {
        let inline_count = self.count.min(INLINE_EXTENT_COUNT);
        let inline_iter = self.inline_extents[..inline_count].iter().flatten();
        let spill_iter = self.spill.iter();
        inline_iter.chain(spill_iter)
    }

    // ── Metrics ───────────────────────────────────────────────────────────────

    /// Total number of extents.
    #[inline]
    pub fn len(&self) -> usize {
        self.count
    }

    /// True if the tree is empty.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    /// Total bytes covered by all extents (ARITH-02).
    pub fn total_data_size(&self) -> u64 {
        self.iter()
            .fold(0u64, |acc, e| acc.saturating_add(e.physical.len))
    }

    /// Total size of non-sparse extents.
    pub fn allocated_data_size(&self) -> u64 {
        self.iter()
            .filter(|e| !e.is_sparse())
            .fold(0u64, |acc, e| acc.saturating_add(e.physical.len))
    }

    /// Total size of sparse extents (holes).
    pub fn sparse_size(&self) -> u64 {
        self.iter()
            .filter(|e| e.is_sparse())
            .fold(0u64, |acc, e| acc.saturating_add(e.physical.len))
    }

    /// Occupancy percentage (real data / total × 100).
    ///
    /// Returns 100 if the tree is empty.
    pub fn coverage_percent(&self) -> u64 {
        let total = self.total_data_size();
        if total == 0 {
            return 100;
        }
        let alloc = self.allocated_data_size();
        alloc.saturating_mul(100).checked_div(total).unwrap_or(100)
    }

    // ── Holes ─────────────────────────────────────────────────────────────────

    /// Returns the first logical hole starting from `start_offset`.
    ///
    /// Iterative (RECUR-01). Returns `None` if the file is dense.
    pub fn find_first_hole_after(&self, start_offset: u64) -> Option<(u64, u64)> {
        let mut cursor = start_offset;
        for e in self.iter() {
            if e.logical_offset > cursor {
                // Hole between `cursor` and `e.logical_offset`.
                return Some((cursor, e.logical_offset));
            }
            // Advance past this extent.
            cursor = match e.logical_end() {
                Ok(end) => end,
                Err(_) => return None,
            };
        }
        None // No hole found.
    }

    /// Returns `true` if the object is dense (no holes).
    pub fn is_dense(&self) -> bool {
        self.find_first_hole_after(0).is_none()
    }

    // ── Merging ───────────────────────────────────────────────────────────────

    /// Merges contiguous extents that share the same flags.
    ///
    /// Iterative (RECUR-01). Modifies the tree in place.
    /// Returns the number of merges performed.
    pub fn merge_contiguous(&mut self) -> usize {
        if self.count < 2 {
            return 0;
        }
        let mut merged: usize = 0;
        // Collect all extents, merge, then rebuild.
        let mut all: Vec<ObjectExtent> = self.iter().cloned().collect();
        let mut i = 0;
        // Iteration: try merging all[i] with all[i+1].
        while i + 1 < all.len() {
            let next = all[i + 1];
            if all[i].try_merge(&next).is_ok() {
                all.remove(i + 1);
                merged = merged.saturating_add(1);
                // Do not advance i: try merging further with the next extent.
            } else {
                i += 1;
            }
        }
        if merged > 0 {
            self.rebuild_from_slice(&all);
            self.stats.merge_count = self.stats.merge_count.saturating_add(merged as u64);
        }
        merged
    }

    // ── Sorting ───────────────────────────────────────────────────────────────

    /// Re-sorts extents by ascending `logical_offset`.
    ///
    /// Used after a sequence of out-of-order insertions.
    pub fn sort_by_logical_offset(&mut self) {
        let mut all: Vec<ObjectExtent> = self.iter().cloned().collect();
        // Insertion sort (RECUR-01: no recursive sort).
        // For small lists (≤ 64), insertion sort is optimal.
        for i in 1..all.len() {
            let mut j = i;
            while j > 0 && all[j - 1].logical_offset > all[j].logical_offset {
                all.swap(j - 1, j);
                j -= 1;
            }
        }
        self.rebuild_from_slice(&all);
    }

    // ── Serialization / Deserialization ───────────────────────────────────────

    /// Serializes all extents to a `Vec<ObjectExtentDisk>`.
    ///
    /// Rule OOM-02: `try_reserve` before push.
    pub fn to_disk_vec(&self) -> ExofsResult<Vec<ObjectExtentDisk>> {
        let mut out = Vec::new();
        out.try_reserve(self.count)
            .map_err(|_| ExofsError::NoMemory)?;
        for e in self.iter() {
            out.push(e.to_disk());
        }
        Ok(out)
    }

    /// Reconstructs the tree from a slice of on-disk entries.
    ///
    /// Extents are validated before insertion (HDR-03 equivalent).
    pub fn from_disk_slice(entries: &[ObjectExtentDisk]) -> ExofsResult<Self> {
        let mut tree = Self::new();
        for d in entries {
            let e = ObjectExtent::from_disk(*d);
            e.validate()?;
            tree.insert(e)?;
        }
        Ok(tree)
    }

    // ── Validation ────────────────────────────────────────────────────────────

    /// Validates the entire tree.
    ///
    /// Checks:
    /// 1. Each extent is individually valid.
    /// 2. Extents are sorted by `logical_offset`.
    /// 3. No logical overlap.
    pub fn validate(&self) -> ExofsResult<()> {
        let mut prev_end: Option<u64> = None;
        for e in self.iter() {
            e.validate()?;
            let lo = e.logical_offset;
            let end = e.logical_end()?;
            if let Some(pe) = prev_end {
                if lo < pe {
                    return Err(ExofsError::Corrupt); // Overlap.
                }
            }
            prev_end = Some(end);
        }
        Ok(())
    }

    // ── Private helpers ───────────────────────────────────────────────────────

    /// Finds the insertion position in `inline_extents` to maintain sorted order.
    fn find_inline_insert_pos(&self, lo: u64) -> usize {
        let max = self.count.min(INLINE_EXTENT_COUNT);
        for i in 0..max {
            if let Some(ref e) = self.inline_extents[i] {
                if e.logical_offset > lo {
                    return i;
                }
            }
        }
        max
    }

    /// Shifts inline extents right starting from `pos`.
    fn inline_shift_right(&mut self, pos: usize) {
        let max = self.count.min(INLINE_EXTENT_COUNT - 1);
        for i in (pos..max).rev() {
            self.inline_extents[i + 1] = self.inline_extents[i];
        }
        self.inline_extents[pos] = None;
    }

    /// Shifts inline extents left starting from `pos + 1`.
    fn inline_shift_left(&mut self, pos: usize) {
        let max = self.count.min(INLINE_EXTENT_COUNT) - 1;
        for i in pos..max {
            self.inline_extents[i] = self.inline_extents[i + 1];
        }
        if max < INLINE_EXTENT_COUNT {
            self.inline_extents[max] = None;
        }
    }

    /// Finds the insertion position in `spill` to maintain sorted order.
    fn find_spill_insert_pos(&self, lo: u64) -> usize {
        for (i, e) in self.spill.iter().enumerate() {
            if e.logical_offset > lo {
                return i;
            }
        }
        self.spill.len()
    }

    /// Rebuilds the tree from a sorted slice.
    fn rebuild_from_slice(&mut self, src: &[ObjectExtent]) {
        self.inline_extents = [None; INLINE_EXTENT_COUNT];
        self.spill.clear();
        self.count = 0;
        let n = src.len().min(INLINE_EXTENT_COUNT);
        for (i, e) in src[..n].iter().enumerate() {
            self.inline_extents[i] = Some(*e);
        }
        if src.len() > INLINE_EXTENT_COUNT {
            self.spill.extend_from_slice(&src[INLINE_EXTENT_COUNT..]);
        }
        self.count = src.len();
    }
}

impl Default for ExtentTree {
    fn default() -> Self {
        Self::new()
    }
}

// ── Display / Debug ────────────────────────────────────────────────────────────

impl fmt::Display for ExtentTree {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "ExtentTree {{ count: {}, total_size: {}, coverage: {}%, \
             sparse: {}, stats: {} }}",
            self.count,
            self.total_data_size(),
            self.coverage_percent(),
            self.sparse_size(),
            self.stats,
        )
    }
}

impl fmt::Debug for ExtentTree {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

// ── ExtentTreeStats ────────────────────────────────────────────────────────────

/// Statistics for `ExtentTree` operations.
///
/// Uses `core::cell::Cell` for interior mutability on `lookup_count`
/// and `lookup_hit` (updated from `&self` methods).
pub struct ExtentTreeStats {
    /// Number of insertions.
    pub insert_count: u64,
    /// Number of removals.
    pub remove_count: u64,
    /// Number of merges.
    pub merge_count: u64,
    /// Number of lookups.
    lookup_count: core::cell::Cell<u64>,
    /// Number of successful lookups.
    lookup_hit: core::cell::Cell<u64>,
    /// Number of validation errors.
    pub validate_err: u64,
}

impl ExtentTreeStats {
    pub const fn new() -> Self {
        Self {
            insert_count: 0,
            remove_count: 0,
            merge_count: 0,
            lookup_count: core::cell::Cell::new(0),
            lookup_hit: core::cell::Cell::new(0),
            validate_err: 0,
        }
    }

    /// Total number of lookups.
    pub fn lookups(&self) -> u64 {
        self.lookup_count.get()
    }

    /// Number of successful lookups.
    pub fn hits(&self) -> u64 {
        self.lookup_hit.get()
    }

    /// Lookup hit rate (×100).
    pub fn hit_rate_x100(&self) -> u64 {
        let total = self.lookup_count.get();
        if total == 0 {
            return 100;
        }
        self.lookup_hit
            .get()
            .saturating_mul(100)
            .checked_div(total)
            .unwrap_or(0)
    }
}

impl Default for ExtentTreeStats {
    fn default() -> Self {
        Self::new()
    }
}

impl Clone for ExtentTreeStats {
    fn clone(&self) -> Self {
        Self {
            insert_count: self.insert_count,
            remove_count: self.remove_count,
            merge_count: self.merge_count,
            lookup_count: core::cell::Cell::new(self.lookup_count.get()),
            lookup_hit: core::cell::Cell::new(self.lookup_hit.get()),
            validate_err: self.validate_err,
        }
    }
}

impl fmt::Debug for ExtentTreeStats {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

impl fmt::Display for ExtentTreeStats {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "ExtentTreeStats {{ inserts: {}, removes: {}, merges: {}, \
             lookups: {}, hit_rate: {}% }}",
            self.insert_count,
            self.remove_count,
            self.merge_count,
            self.lookup_count.get(),
            self.hit_rate_x100(),
        )
    }
}

// ── Tests ──────────────────────────────────────────────────────────────────────

#[cfg(test)]
use crate::fs::exofs::test_support::TestUnwrapExt;
#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::exofs::core::DiskOffset;
    use crate::fs::exofs::objects::extent::EXTENT_FLAG_SPARSE;

    fn mk_extent(lo: u64, len: u64) -> ObjectExtent {
        ObjectExtent::new(lo, DiskOffset(lo + 0x10000), len, 0)
    }

    fn mk_sparse(lo: u64, len: u64) -> ObjectExtent {
        ObjectExtent::new(lo, DiskOffset(0), len, EXTENT_FLAG_SPARSE)
    }

    #[test]
    fn test_insert_and_find() {
        let mut tree = ExtentTree::new();
        tree.insert(mk_extent(0, 0x1000)).test_unwrap();
        tree.insert(mk_extent(0x1000, 0x1000)).test_unwrap();
        tree.insert(mk_extent(0x2000, 0x1000)).test_unwrap();

        assert!(tree.find_extent_for_offset(0x500).is_some());
        assert!(tree.find_extent_for_offset(0x1800).is_some());
        assert!(tree.find_extent_for_offset(0x3000).is_none());
    }

    #[test]
    fn test_overlap_rejected() {
        let mut tree = ExtentTree::new();
        tree.insert(mk_extent(0, 0x2000)).test_unwrap();
        // Overlap: must fail.
        assert!(tree.insert(mk_extent(0x1000, 0x1000)).is_err());
    }

    #[test]
    fn test_merge_contiguous() {
        let mut tree = ExtentTree::new();
        for lo in (0u64..8).map(|i| i * 0x1000) {
            tree.insert(mk_extent(lo, 0x1000)).test_unwrap();
        }
        let n = tree.merge_contiguous();
        // All contiguous extents were merged into one.
        assert!(n > 0);
        assert_eq!(tree.len(), 1);
    }

    #[test]
    fn test_spill_over_inline() {
        let mut tree = ExtentTree::new();
        for i in 0..12u64 {
            tree.insert(mk_extent(i * 0x1000, 0x1000)).test_unwrap();
        }
        assert_eq!(tree.len(), 12);
        // The last 4 are in spill.
        assert_eq!(tree.spill.len(), 4);
    }

    #[test]
    fn test_total_data_size() {
        let mut tree = ExtentTree::new();
        tree.insert(mk_extent(0, 0x1000)).test_unwrap();
        tree.insert(mk_extent(0x2000, 0x2000)).test_unwrap();
        assert_eq!(tree.total_data_size(), 0x3000);
    }

    #[test]
    fn test_sparse_size() {
        let mut tree = ExtentTree::new();
        tree.insert(mk_extent(0, 0x1000)).test_unwrap(); // dense
        tree.insert(mk_sparse(0x2000, 0x1000)).test_unwrap(); // sparse
        assert_eq!(tree.sparse_size(), 0x1000);
        assert_eq!(tree.allocated_data_size(), 0x1000);
    }

    #[test]
    fn test_remove_at_offset() {
        let mut tree = ExtentTree::new();
        tree.insert(mk_extent(0, 0x1000)).test_unwrap();
        tree.insert(mk_extent(0x1000, 0x1000)).test_unwrap();
        let removed = tree.remove_at_offset(0x500).test_unwrap();
        assert_eq!(removed.logical_offset, 0);
        assert_eq!(tree.len(), 1);
    }

    #[test]
    fn test_validate_sorted() {
        let mut tree = ExtentTree::new();
        tree.insert(mk_extent(0x2000, 0x1000)).test_unwrap();
        tree.insert(mk_extent(0, 0x1000)).test_unwrap(); // inserted before
        tree.validate().test_unwrap(); // must be sorted
    }

    #[test]
    fn test_disk_roundtrip() {
        let mut tree = ExtentTree::new();
        tree.insert(mk_extent(0, 0x1000)).test_unwrap();
        tree.insert(mk_extent(0x2000, 0x1000)).test_unwrap();
        let disk = tree.to_disk_vec().test_unwrap();
        let tree2 = ExtentTree::from_disk_slice(&disk).test_unwrap();
        assert_eq!(tree2.len(), 2);
        assert_eq!(tree2.total_data_size(), tree.total_data_size());
    }
}
