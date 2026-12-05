// kernel/src/fs/exofs/gc/epoch_scanner.rs
//
// ==============================================================================
// EpochRoots Scanner for the GC Scan Phase (GC-06)
// Ring 0 . no_std . Exo-OS
//
// This module reads EpochRoots from slots A/B/C to build the initial set
// of GC roots (grey roots) before the tricolor marking phase.
//
// Compliance:
//   GC-06 : GC roots = EpochRoots from valid A/B/C slots
//   DEAD-01 : never acquire EPOCH_COMMIT_LOCK
//   RECUR-01 : all processing iterative, not recursive
//   OOM-02 : try_reserve before every push
//   DAG-01 : no imports from ipc/, process/, arch/
// ==============================================================================

use alloc::collections::BTreeSet;
use alloc::vec::Vec;
use core::fmt;

use crate::fs::exofs::core::{BlobId, DiskOffset, EpochId, ExofsError, ExofsResult, ObjectId};
use crate::fs::exofs::epoch::epoch_root::EpochRootInMemory;
use crate::fs::exofs::epoch::epoch_slots::EpochSlot;
use crate::fs::exofs::gc::tricolor::TricolorWorkspace;
use crate::scheduler::sync::spinlock::SpinLock;

// ==============================================================================
// Constants
// ==============================================================================

/// Maximum number of root objects scanned per pass.
pub const MAX_SCAN_ROOTS: usize = 262_144;

/// Maximum number of BlobIds extracted from a single EpochRoot.
pub const MAX_BLOBS_PER_ROOT: usize = 65_536;

// ==============================================================================
// RootObject — a root object extracted from an EpochRoot
// ==============================================================================

/// An object identified from a scanned EpochRoot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct RootObject {
    /// Object identifier.
    pub object_id: ObjectId,
    /// On-disk offset of the object (from EpochRootEntry).
    pub disk_offset: DiskOffset,
    /// Source slot (A, B, or C).
    pub slot: EpochSlot,
    /// Epoch in which the object was seen.
    pub epoch_id: EpochId,
    /// Whether the object is marked as deleted.
    pub is_deleted: bool,
}

// ==============================================================================
// SlotScanResult — result of scanning a slot
// ==============================================================================

/// Scan result for an individual EpochRoot slot.
#[derive(Debug, Default, Clone)]
pub struct SlotScanResult {
    pub slot: EpochSlot,
    pub epoch_id: EpochId,
    /// Modified objects found.
    pub modified_count: usize,
    /// Deleted objects found.
    pub deleted_count: usize,
    /// Error encountered during scan (if present, the slot is skipped).
    pub scan_error: Option<ExofsError>,
}

impl Default for EpochSlot {
    fn default() -> Self {
        EpochSlot::A
    }
}

// ==============================================================================
// ScanStats — full scan statistics
// ==============================================================================

/// Scan statistics across all GC-06 slots.
#[derive(Debug, Default, Clone)]
pub struct ScanStats {
    /// Slots scanned.
    pub slots_scanned: u64,
    /// Valid slots.
    pub slots_valid: u64,
    /// Skipped slots (error or empty).
    pub slots_skipped: u64,
    /// Total number of root objects extracted.
    pub roots_extracted: u64,
    /// Number of non-deleted objects (live candidates).
    pub live_roots: u64,
    /// Number of objects marked deleted.
    pub deleted_roots: u64,
    /// BlobIds greyed in the workspace.
    pub blobs_greyed: u64,
    /// GcQueueFull queue errors.
    pub queue_full_errors: u64,
}

impl fmt::Display for ScanStats {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "ScanStats[slots={}/{} roots={} live={} del={} blobs_greyed={} qfull={}]",
            self.slots_valid,
            self.slots_scanned,
            self.roots_extracted,
            self.live_roots,
            self.deleted_roots,
            self.blobs_greyed,
            self.queue_full_errors,
        )
    }
}

// ==============================================================================
// EpochScanSnapshot — snapshot of extracted roots
// ==============================================================================

/// Full result of an EpochRoots scan.
#[derive(Debug, Default, Clone)]
pub struct EpochScanSnapshot {
    /// All extracted root objects.
    pub root_objects: Vec<RootObject>,
    /// Set of deleted ObjectIds (do NOT grey).
    pub deleted_set: BTreeSet<ObjectId>,
    /// Scan stats.
    pub stats: ScanStats,
}

impl EpochScanSnapshot {
    /// Builds an empty snapshot.
    pub fn empty() -> Self {
        Self::default()
    }

    /// Live (non-deleted) objects.
    pub fn live_objects(&self) -> impl Iterator<Item = &RootObject> {
        self.root_objects.iter().filter(|r| !r.is_deleted)
    }

    /// Is an object marked deleted in this scan?
    pub fn is_deleted(&self, oid: &ObjectId) -> bool {
        self.deleted_set.contains(oid)
    }

    /// Number of live roots.
    pub fn live_count(&self) -> usize {
        self.root_objects.iter().filter(|r| !r.is_deleted).count()
    }
}

// ==============================================================================
// BlobLookup — trait for ObjectId -> BlobIds resolution
// ==============================================================================

/// Trait allowing EpochScanner to resolve ObjectId to BlobIds.
///
/// Implement this trait to connect the scanner to the object table.
pub trait BlobLookup {
    fn blobs_for_object(&self, oid: &ObjectId) -> &[BlobId];
}

/// Empty implementation for tests.
pub struct EmptyBlobLookup;

impl BlobLookup for EmptyBlobLookup {
    fn blobs_for_object(&self, _oid: &ObjectId) -> &[BlobId] {
        &[]
    }
}

// ==============================================================================
// EpochScannerInner — protected data
// ==============================================================================

struct EpochScannerInner {
    /// Last scan snapshot.
    last_snapshot: Option<EpochScanSnapshot>,
    /// Cumulative stats.
    total_stats: ScanStats,
    /// Number of scan passes.
    pass_count: u64,
}

// ==============================================================================
// EpochScanner — thread-safe facade
// ==============================================================================

/// EpochRoots scanner for the GC scan phase.
pub struct EpochScanner {
    inner: SpinLock<EpochScannerInner>,
}

impl EpochScanner {
    pub const fn new() -> Self {
        Self {
            inner: SpinLock::new(EpochScannerInner {
                last_snapshot: None,
                total_stats: ScanStats {
                    slots_scanned: 0,
                    slots_valid: 0,
                    slots_skipped: 0,
                    roots_extracted: 0,
                    live_roots: 0,
                    deleted_roots: 0,
                    blobs_greyed: 0,
                    queue_full_errors: 0,
                },
                pass_count: 0,
            }),
        }
    }

    // ── Main scan (GC-06) ────────────────────────────────────────────────────

    /// Scans the provided EpochRoots and extracts GC root objects.
    ///
    /// # Arguments
    /// - `epoch_roots`: a slice of EpochRootInMemory for each slot (A, B, C)
    ///   in the same order as `EpochSlot::all()`.
    ///   If a slot is unavailable, pass `None`.
    ///
    /// GC-06: roots = non-deleted objects from all valid slots.
    /// DEAD-01: this method NEVER acquires EPOCH_COMMIT_LOCK.
    pub fn scan(
        &self,
        epoch_roots: &[Option<&EpochRootInMemory>],
    ) -> ExofsResult<EpochScanSnapshot> {
        let slots = EpochSlot::all(); // [SlotA, SlotB, SlotC]
        let mut snapshot = EpochScanSnapshot::empty();
        let mut stats = ScanStats::default();

        // RECUR-01: iterate over slots, no recursion.
        for (i, slot) in slots.iter().enumerate() {
            stats.slots_scanned = stats.slots_scanned.saturating_add(1);

            let root = match epoch_roots.get(i).and_then(|r| *r) {
                Some(r) => r,
                None => {
                    stats.slots_skipped = stats.slots_skipped.saturating_add(1);
                    continue;
                }
            };

            let result = self.scan_single_root(root, *slot, &mut snapshot)?;
            stats.slots_valid = stats.slots_valid.saturating_add(1);
            stats.roots_extracted = stats
                .roots_extracted
                .saturating_add(result.modified_count as u64)
                .saturating_add(result.deleted_count as u64);
            stats.live_roots = stats
                .live_roots
                .saturating_add(result.modified_count as u64);
            stats.deleted_roots = stats
                .deleted_roots
                .saturating_add(result.deleted_count as u64);
        }

        snapshot.stats = stats.clone();

        // Update internal state.
        {
            let mut g = self.inner.lock();
            g.pass_count = g.pass_count.saturating_add(1);
            // Accumulate total stats.
            g.total_stats.slots_scanned = g
                .total_stats
                .slots_scanned
                .saturating_add(stats.slots_scanned);
            g.total_stats.roots_extracted = g
                .total_stats
                .roots_extracted
                .saturating_add(stats.roots_extracted);
            g.total_stats.live_roots = g.total_stats.live_roots.saturating_add(stats.live_roots);
            g.total_stats.deleted_roots = g
                .total_stats
                .deleted_roots
                .saturating_add(stats.deleted_roots);
            g.last_snapshot = Some(snapshot.clone());
        }

        Ok(snapshot)
    }

    /// Scans a single EpochRoot and adds the objects to the snapshot.
    fn scan_single_root(
        &self,
        root: &EpochRootInMemory,
        slot: EpochSlot,
        snapshot: &mut EpochScanSnapshot,
    ) -> ExofsResult<SlotScanResult> {
        let mut result = SlotScanResult {
            slot,
            epoch_id: root.epoch_id,
            modified_count: 0,
            deleted_count: 0,
            scan_error: None,
        };

        // 1. Traverse modified objects (potential live objects).
        for entry in &root.modified_objects {
            if snapshot.root_objects.len() >= MAX_SCAN_ROOTS {
                break;
            }

            let oid_bytes = entry.object_id;
            let oid = ObjectId(oid_bytes);

            let ro = RootObject {
                object_id: oid,
                disk_offset: DiskOffset(entry.disk_offset),
                slot,
                epoch_id: root.epoch_id,
                is_deleted: false,
            };

            snapshot
                .root_objects
                .try_reserve(1)
                .map_err(|_| ExofsError::NoMemory)?;
            snapshot.root_objects.push(ro);
            result.modified_count = result.modified_count.saturating_add(1);
        }

        // 2. Traverse deleted objects.
        for oid in &root.deleted_objects {
            if snapshot.root_objects.len() >= MAX_SCAN_ROOTS {
                break;
            }

            let ro = RootObject {
                object_id: *oid,
                disk_offset: DiskOffset::zero(),
                slot,
                epoch_id: root.epoch_id,
                is_deleted: true,
            };

            snapshot
                .root_objects
                .try_reserve(1)
                .map_err(|_| ExofsError::NoMemory)?;
            snapshot.root_objects.push(ro);

            snapshot.deleted_set.insert(*oid);
            result.deleted_count = result.deleted_count.saturating_add(1);
        }

        Ok(result)
    }

    // ── Building the grey set (GC-06 -> tricolor) ────────────────────────────

    /// From a scan snapshot, greys all BlobIds associated with
    /// live objects in a TricolorWorkspace.
    ///
    /// `lookup` is used to resolve ObjectId -> BlobIds.
    ///
    /// Returns the number of greyed BlobIds.
    pub fn build_grey_set<L: BlobLookup>(
        &self,
        snapshot: &EpochScanSnapshot,
        workspace: &mut TricolorWorkspace,
        lookup: &L,
    ) -> ExofsResult<u64> {
        let mut greyed: BTreeSet<BlobId> = BTreeSet::new();
        let mut count: u64 = 0;
        let mut queue_full: u64 = 0;

        // RECUR-01: iterative loop.
        for ro in snapshot.live_objects() {
            if snapshot.is_deleted(&ro.object_id) {
                continue;
            }

            let blobs = lookup.blobs_for_object(&ro.object_id);
            for &blob_id in blobs {
                if greyed.contains(&blob_id) {
                    continue;
                }
                if greyed.len() >= MAX_BLOBS_PER_ROOT {
                    break;
                }
                greyed.insert(blob_id);

                match workspace.grey(blob_id) {
                    Ok(()) => {
                        count = count.saturating_add(1);
                    }
                    Err(ExofsError::GcQueueFull) => {
                        queue_full = queue_full.saturating_add(1);
                        // GC-03: queue full, cannot proceed further.
                        // The next pass will handle the remaining nodes.
                    }
                    Err(e) => return Err(e),
                }
            }
        }

        // Update stats.
        {
            let mut g = self.inner.lock();
            g.total_stats.blobs_greyed = g.total_stats.blobs_greyed.saturating_add(count);
            g.total_stats.queue_full_errors =
                g.total_stats.queue_full_errors.saturating_add(queue_full);
        }

        Ok(count)
    }

    /// All-in-one version: scan + build grey set.
    ///
    /// Returns the snapshot and stats.
    pub fn scan_and_grey<L: BlobLookup>(
        &self,
        epoch_roots: &[Option<&EpochRootInMemory>],
        workspace: &mut TricolorWorkspace,
        lookup: &L,
    ) -> ExofsResult<EpochScanSnapshot> {
        let snapshot = self.scan(epoch_roots)?;
        let _greyed = self.build_grey_set(&snapshot, workspace, lookup)?;
        Ok(snapshot)
    }

    // ── Accessors ───────────────────────────────────────────────────────────

    /// Last scan snapshot.
    pub fn last_snapshot(&self) -> Option<EpochScanSnapshot> {
        self.inner.lock().last_snapshot.clone()
    }

    /// Number of scan passes.
    pub fn pass_count(&self) -> u64 {
        self.inner.lock().pass_count
    }

    /// Cumulative stats.
    pub fn total_stats(&self) -> ScanStats {
        self.inner.lock().total_stats.clone()
    }

    /// Reset scanner (new GC pass).
    pub fn reset(&self) {
        let mut g = self.inner.lock();
        g.last_snapshot = None;
    }
}

// ==============================================================================
// Global instance
// ==============================================================================

/// Global EpochRoots scanner for the GC.
pub static EPOCH_SCANNER: EpochScanner = EpochScanner::new();

// ==============================================================================
// Tests
// ==============================================================================

#[cfg(test)]
use crate::fs::exofs::test_support::TestUnwrapExt;
#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::exofs::core::{BlobId, EpochId, ObjectId};
    use crate::fs::exofs::epoch::epoch_root::EpochRootInMemory;
    use crate::fs::exofs::epoch::EpochRootEntry;
    use crate::fs::exofs::gc::tricolor::{BlobNode, TricolorWorkspace};
    use alloc::collections::BTreeMap;

    fn oid(b: u8) -> ObjectId {
        let mut a = [0u8; 32];
        a[0] = b;
        ObjectId(a)
    }

    fn bid(b: u8) -> BlobId {
        let mut a = [0u8; 32];
        a[0] = b;
        BlobId(a)
    }

    fn offset(n: u64) -> DiskOffset {
        DiskOffset(n)
    }

    fn eid(n: u64) -> EpochId {
        EpochId(n)
    }

    struct SimpleLookup {
        map: BTreeMap<ObjectId, Vec<BlobId>>,
    }

    impl BlobLookup for SimpleLookup {
        fn blobs_for_object(&self, oid: &ObjectId) -> &[BlobId] {
            self.map.get(oid).map(Vec::as_slice).unwrap_or(&[])
        }
    }

    #[test]
    fn test_scan_empty_roots() {
        let scanner = EpochScanner::new();
        let snap = scanner.scan(&[]).test_unwrap();
        assert_eq!(snap.root_objects.len(), 0);
        assert_eq!(snap.live_count(), 0);
    }

    #[test]
    fn test_scan_single_modified_object() {
        let scanner = EpochScanner::new();
        let mut root = EpochRootInMemory::new(eid(42));
        root.add_modified(oid(1), offset(1024), EpochRootEntry::FLAG_MODIFIED)
            .test_unwrap();

        let snap = scanner.scan(&[Some(&root), None, None]).test_unwrap();
        assert_eq!(snap.live_count(), 1);
        assert_eq!(snap.stats.slots_valid, 1);
    }

    #[test]
    fn test_scan_deleted_not_live() {
        let scanner = EpochScanner::new();
        let mut root = EpochRootInMemory::new(eid(10));
        root.add_deleted(oid(5)).test_unwrap();

        let snap = scanner.scan(&[Some(&root), None, None]).test_unwrap();
        assert!(snap.is_deleted(&oid(5)));
        assert_eq!(snap.live_count(), 0);
        assert_eq!(snap.stats.deleted_roots, 1);
    }

    #[test]
    fn test_build_grey_set() {
        let scanner = EpochScanner::new();
        let mut root = EpochRootInMemory::new(eid(5));
        root.add_modified(oid(1), offset(512), EpochRootEntry::FLAG_CREATED)
            .test_unwrap();

        // Lookup: oid(1) -> [bid(10), bid(11)]
        let mut map = BTreeMap::new();
        map.insert(oid(1), alloc::vec![bid(10), bid(11)]);
        let lookup = SimpleLookup { map };

        let mut ws = TricolorWorkspace::new().test_unwrap();
        ws.insert_node(BlobNode::new(bid(10), 512, 1, 5, 0, false));
        ws.insert_node(BlobNode::new(bid(11), 256, 1, 5, 0, false));

        let snap = scanner.scan(&[Some(&root), None, None]).test_unwrap();
        let count = scanner
            .build_grey_set(&snap, &mut ws, &lookup)
            .test_unwrap();

        assert_eq!(count, 2);
        assert_eq!(ws.grey_queue_len(), 2);
    }

    #[test]
    fn test_three_slots_merged() {
        let scanner = EpochScanner::new();

        let mut root_a = EpochRootInMemory::new(eid(1));
        root_a
            .add_modified(oid(1), offset(0), EpochRootEntry::FLAG_CREATED)
            .test_unwrap();

        let mut root_b = EpochRootInMemory::new(eid(2));
        root_b
            .add_modified(oid(2), offset(0), EpochRootEntry::FLAG_MODIFIED)
            .test_unwrap();

        let mut root_c = EpochRootInMemory::new(eid(3));
        root_c
            .add_modified(oid(3), offset(0), EpochRootEntry::FLAG_MODIFIED)
            .test_unwrap();

        let snap = scanner
            .scan(&[Some(&root_a), Some(&root_b), Some(&root_c)])
            .test_unwrap();
        assert_eq!(snap.stats.slots_valid, 3);
        assert_eq!(snap.live_count(), 3);
    }
}
