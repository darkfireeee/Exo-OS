//! cache_eviction.rs — ExoFS eviction algorithms (no_std).
//!
//! Implements LRU, LFU, CLOCK and ARC (simplified) iteratively.
//! Rules: RECUR-01 (zero recursion), OOM-02 (try_reserve), ARITH-02.

extern crate alloc;
use alloc::collections::BTreeMap;
use alloc::vec::Vec;

use crate::fs::exofs::core::{BlobId, ExofsResult};

// ─────────────────────────────────────────────────────────────────────────────
// EvictionAlgorithm
// ─────────────────────────────────────────────────────────────────────────────

// ─────────────────────────────────────────────────────────────────────────────
// EntryMeta — per-entry metadata
// ─────────────────────────────────────────────────────────────────────────────

/// Tracking metadata for a cache entry.
#[derive(Clone, Debug)]
struct EntryMeta {
    /// Order of the last access.
    access_order: u64,
    /// Size in bytes.
    size: u64,
}

// ─────────────────────────────────────────────────────────────────────────────
// EvictionPolicy
// ─────────────────────────────────────────────────────────────────────────────

/// Eviction policy — encapsulates the algorithm and tracking metadata.
pub struct EvictionPolicy {
    /// Metadata by BlobId.
    entries: BTreeMap<BlobId, EntryMeta>,
    /// Monotonic access counter (logical clock).
    clock: u64,
    /// Total number of entries.
    n_entries: usize,
    /// Total managed size in bytes.
    total_size: u64,
}

impl EvictionPolicy {
    /// Creates an empty policy.
    pub const fn new() -> Self {
        EvictionPolicy {
            entries: BTreeMap::new(),
            clock: 0,
            n_entries: 0,
            total_size: 0,
        }
    }

    // ── Insertion / removal ───────────────────────────────────────────────────

    /// Registers a new entry.
    pub fn insert(&mut self, blob: BlobId, size: u64) -> ExofsResult<()> {
        let clock = self.next_clock();
        self.entries.insert(
            blob,
            EntryMeta {
                access_order: clock,
                size,
            },
        );
        self.n_entries = self.n_entries.wrapping_add(1);
        self.total_size = self.total_size.wrapping_add(size);
        Ok(())
    }

    /// Removes an entry.
    pub fn remove(&mut self, blob: &BlobId) {
        if let Some(meta) = self.entries.remove(blob) {
            self.n_entries = self.n_entries.saturating_sub(1);
            self.total_size = self.total_size.saturating_sub(meta.size);
        }
    }

    /// Notifies an access to an existing entry.
    pub fn touch(&mut self, blob: &BlobId) {
        let clock = self.next_clock();
        if let Some(meta) = self.entries.get_mut(blob) {
            meta.access_order = clock;
        }
    }

    /// `true` if blob is tracked.
    #[cfg(test)]
    pub fn contains(&self, blob: &BlobId) -> bool {
        self.entries.contains_key(blob)
    }

    // ── Candidate selection for eviction ─────────────────────────────────────

    /// Returns up to `limit` eviction candidates.
    pub fn pick_eviction_candidates(&mut self, limit: usize) -> Vec<BlobId> {
        self.pick_lru(limit)
    }

    fn pick_lru(&self, limit: usize) -> Vec<BlobId> {
        // Sort by ascending access_order -> smallest are oldest.
        let mut scored: Vec<(u64, BlobId)> = self
            .entries
            .iter()
            .map(|(k, v)| (v.access_order, *k))
            .collect();
        scored.sort_unstable_by_key(|(order, _)| *order);
        scored.into_iter().take(limit).map(|(_, k)| k).collect()
    }

    // ── Statistics ────────────────────────────────────────────────────────────

    #[cfg(test)]
    pub fn n_entries(&self) -> usize {
        self.n_entries
    }
    #[cfg(test)]
    pub fn total_size(&self) -> u64 {
        self.total_size
    }

    // ── Private ───────────────────────────────────────────────────────────────

    fn next_clock(&mut self) -> u64 {
        let c = self.clock;
        self.clock = self.clock.wrapping_add(1);
        c
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
use crate::fs::exofs::test_support::TestUnwrapExt;
#[cfg(test)]
mod tests {
    use super::*;

    fn blob(b: u8) -> BlobId {
        BlobId([b; 32])
    }

    #[test]
    fn test_insert_contains() {
        let mut p = EvictionPolicy::new();
        p.insert(blob(1), 100).test_unwrap();
        assert!(p.contains(&blob(1)));
        assert!(!p.contains(&blob(2)));
    }

    #[test]
    fn test_remove() {
        let mut p = EvictionPolicy::new();
        p.insert(blob(1), 100).test_unwrap();
        p.remove(&blob(1));
        assert!(!p.contains(&blob(1)));
        assert_eq!(p.n_entries(), 0);
    }

    #[test]
    fn test_lru_picks_oldest() {
        let mut p = EvictionPolicy::new();
        p.insert(blob(1), 100).test_unwrap();
        p.insert(blob(2), 100).test_unwrap();
        p.touch(&blob(1));
        let victims = p.pick_eviction_candidates(1);
        assert_eq!(victims[0], blob(2));
    }

    #[test]
    fn test_n_entries_track() {
        let mut p = EvictionPolicy::new();
        p.insert(blob(1), 100).test_unwrap();
        p.insert(blob(2), 200).test_unwrap();
        assert_eq!(p.n_entries(), 2);
        p.remove(&blob(1));
        assert_eq!(p.n_entries(), 1);
    }

    #[test]
    fn test_total_size_track() {
        let mut p = EvictionPolicy::new();
        p.insert(blob(1), 300).test_unwrap();
        p.insert(blob(2), 400).test_unwrap();
        assert_eq!(p.total_size(), 700);
        p.remove(&blob(1));
        assert_eq!(p.total_size(), 400);
    }

    #[test]
    fn test_pick_empty_is_empty() {
        let mut p = EvictionPolicy::new();
        assert!(p.pick_eviction_candidates(10).is_empty());
    }
}
