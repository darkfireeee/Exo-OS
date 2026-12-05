// kernel/src/fs/exofs/gc/orphan_collector.rs
//
// ==============================================================================
// ExoFS Orphan Objects and Blobs Collector
// Ring 0 . no_std . Exo-OS
//
// This module identifies objects and blobs that are no longer reachable
// from any valid EpochRoot (slots A/B/C).
//
// Algorithm:
//   1. Traverse known objects in REFERENCE_TRACKER
//   2. Mark as reachable all objects present in at least one valid
//      EpochRoot (reachable set = epoch_scanner snapshot)
//   3. Unmarked objects = orphans
//   4. Resolve their BlobIds via REFERENCE_TRACKER
//   5. Send orphaned blobs to deferred deletion
//
// Compliance:
//   GC-01 : deferred deletion (via BLOB_REFCOUNT)
//   GC-07 : never delete an EPOCH_PINNED blob
//   RECUR-01 : iterative BFS traversal
//   OOM-02 : try_reserve before push
//   ARITH-02 : saturating_*
//   DAG-01 : no imports from ipc/, process/, arch/
// ==============================================================================

use alloc::collections::BTreeSet;
use alloc::vec::Vec;
use core::fmt;

use crate::fs::exofs::core::{BlobId, EpochId, ExofsError, ExofsResult, ObjectId};
use crate::fs::exofs::epoch::epoch_pin::is_epoch_pinned;
use crate::fs::exofs::gc::blob_refcount::BLOB_REFCOUNT;
use crate::fs::exofs::gc::epoch_scanner::EpochScanSnapshot;
use crate::fs::exofs::gc::gc_metrics::GC_METRICS;
use crate::fs::exofs::gc::gc_state::GC_STATE;
use crate::fs::exofs::gc::reference_tracker::REFERENCE_TRACKER;
use crate::scheduler::sync::spinlock::SpinLock;

// ==============================================================================
// Constants
// ==============================================================================

/// Maximum number of orphans processed per pass.
pub const MAX_ORPHANS_PER_PASS: usize = 65536;

/// Batch size for orphan processing.
pub const ORPHAN_BATCH_SIZE: usize = 256;

// ==============================================================================
// OrphanResult — orphan collection result
// ==============================================================================

/// Result of an orphan collection pass.
#[derive(Debug, Default, Clone)]
pub struct OrphanResult {
    /// Total objects analyzed.
    pub objects_analyzed: u64,
    /// Objects reachable from EpochRoots.
    pub objects_reachable: u64,
    /// Orphaned objects detected.
    pub objects_orphaned: u64,
    /// Orphaned blobs detected.
    pub blobs_orphaned: u64,
    /// Blobs sent to deferred deletion.
    pub blobs_deferred: u64,
    /// Blobs skipped because EPOCH_PINNED (GC-07).
    pub pinned_skipped: u64,
    /// Bytes freed (deferred).
    pub bytes_deferred: u64,
    /// Queue-full errors.
    pub deferred_full_errs: u64,
    /// Phase complete.
    pub phase_complete: bool,
}

impl fmt::Display for OrphanResult {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "OrphanResult[analyzed={} reach={} orph_obj={} orph_blob={} defer={} bytes={} pinned={}]",
            self.objects_analyzed,
            self.objects_reachable,
            self.objects_orphaned,
            self.blobs_orphaned,
            self.blobs_deferred,
            self.bytes_deferred,
            self.pinned_skipped,
        )
    }
}

// ==============================================================================
// OrphanCollectorInner
// ==============================================================================

struct OrphanCollectorInner {
    total_result: OrphanResult,
    pass_count: u64,
}

// ==============================================================================
// OrphanCollector — thread-safe facade
// ==============================================================================

/// Collector of orphaned objects and blobs.
pub struct OrphanCollector {
    inner: SpinLock<OrphanCollectorInner>,
}

impl OrphanCollector {
    pub const fn new() -> Self {
        Self {
            inner: SpinLock::new(OrphanCollectorInner {
                total_result: OrphanResult {
                    objects_analyzed: 0,
                    objects_reachable: 0,
                    objects_orphaned: 0,
                    blobs_orphaned: 0,
                    blobs_deferred: 0,
                    pinned_skipped: 0,
                    bytes_deferred: 0,
                    deferred_full_errs: 0,
                    phase_complete: false,
                },
                pass_count: 0,
            }),
        }
    }

    // ── Main phase ───────────────────────────────────────────────────────────

    /// Collects orphaned objects and blobs using the EpochRoots scan
    /// snapshot as the set of reachable roots.
    ///
    /// # Arguments
    /// - `scan_snapshot`: the snapshot produced by EpochScanner::scan()
    /// - `current_epoch`: current epoch for the deferred queue
    pub fn collect_orphans(
        &self,
        scan_snapshot: &EpochScanSnapshot,
        current_epoch: EpochId,
    ) -> ExofsResult<OrphanResult> {
        // Set of ObjectIds reachable from EpochRoots.
        let reachable: BTreeSet<ObjectId> = scan_snapshot
            .live_objects()
            .map(|ro| ro.object_id)
            .collect();

        // Set of deleted ObjectIds.
        let deleted: &BTreeSet<ObjectId> = &scan_snapshot.deleted_set;

        // All objects known in the reference tracker.
        let all_objects: Vec<ObjectId> = REFERENCE_TRACKER.all_objects();

        let mut result = OrphanResult::default();
        result.objects_analyzed = all_objects.len() as u64;
        result.objects_reachable = reachable.len() as u64;

        // T17-002: If no roots are reachable while the tracker contains
        // live objects, the snapshot is incomplete or roots are not ready.
        // Abort the pass to prevent erroneous deletion of all live data.
        if reachable.is_empty() && !all_objects.is_empty() {
            return Ok(result);
        }

        // Identify orphans: unreachable and not in deleted
        // (deleted objects are handled by the sweeper).
        let mut orphan_blobs: BTreeSet<BlobId> = BTreeSet::new();

        for &oid in &all_objects {
            if reachable.contains(&oid) || deleted.contains(&oid) {
                continue;
            }

            // This object is orphaned.
            result.objects_orphaned = result.objects_orphaned.saturating_add(1);

            // Resolve its blobs.
            let blobs = REFERENCE_TRACKER.get_obj_refs(&oid);
            for &bid in &blobs {
                orphan_blobs.insert(bid);
            }

            // Also blobs reachable via this object (sub-blobs).
            if let Ok(reachable_blobs) = REFERENCE_TRACKER.all_reachable_blobs(&oid) {
                for bid in reachable_blobs {
                    orphan_blobs.insert(bid);
                }
            }
        }

        result.blobs_orphaned = orphan_blobs.len() as u64;

        // Process orphaned blobs in batches.
        let orphan_vec: Vec<BlobId> = orphan_blobs.into_iter().collect();
        let mut processed = 0usize;

        for batch_start in (0..orphan_vec.len()).step_by(ORPHAN_BATCH_SIZE) {
            if processed >= MAX_ORPHANS_PER_PASS {
                break;
            }

            let batch_end = (batch_start + ORPHAN_BATCH_SIZE).min(orphan_vec.len());
            let batch = &orphan_vec[batch_start..batch_end];

            for &blob_id in batch {
                if processed >= MAX_ORPHANS_PER_PASS {
                    break;
                }

                let (create_epoch, phys_size) = BLOB_REFCOUNT.get_epoch_and_size(&blob_id);

                // GC-07: do not delete if epoch is pinned.
                if is_epoch_pinned(create_epoch) {
                    result.pinned_skipped = result.pinned_skipped.saturating_add(1);
                    processed = processed.saturating_add(1);
                    continue;
                }

                // Decrement and defer via BLOB_REFCOUNT (GC-01).
                match BLOB_REFCOUNT.dec(&blob_id, current_epoch) {
                    Ok(deferred) => {
                        if deferred.0 == 0 {
                            result.blobs_deferred = result.blobs_deferred.saturating_add(1);
                            result.bytes_deferred = result.bytes_deferred.saturating_add(phys_size);
                        }
                    }
                    Err(ExofsError::Resource) => {
                        result.deferred_full_errs = result.deferred_full_errs.saturating_add(1);
                    }
                    Err(_) => {
                        result.deferred_full_errs = result.deferred_full_errs.saturating_add(1);
                    }
                }

                processed = processed.saturating_add(1);
            }
        }

        result.phase_complete = processed < MAX_ORPHANS_PER_PASS;

        // Update metrics.
        GC_METRICS.add_blobs_collected(result.blobs_deferred);
        GC_METRICS.add_bytes_freed(result.bytes_deferred);
        GC_METRICS.add_orphans_collected(result.objects_orphaned);
        GC_METRICS.add_pinned_skipped(result.pinned_skipped);

        // Record in GC state.
        GC_STATE.record_orphans(result.objects_orphaned);

        // Internal stats.
        {
            let mut g = self.inner.lock();
            g.pass_count = g.pass_count.saturating_add(1);
            let t = &mut g.total_result;
            t.objects_analyzed = t.objects_analyzed.saturating_add(result.objects_analyzed);
            t.objects_reachable = t.objects_reachable.saturating_add(result.objects_reachable);
            t.objects_orphaned = t.objects_orphaned.saturating_add(result.objects_orphaned);
            t.blobs_orphaned = t.blobs_orphaned.saturating_add(result.blobs_orphaned);
            t.blobs_deferred = t.blobs_deferred.saturating_add(result.blobs_deferred);
            t.pinned_skipped = t.pinned_skipped.saturating_add(result.pinned_skipped);
            t.bytes_deferred = t.bytes_deferred.saturating_add(result.bytes_deferred);
            t.deferred_full_errs = t
                .deferred_full_errs
                .saturating_add(result.deferred_full_errs);
        }

        Ok(result)
    }

    // ── Orphaned blobs-only collection ───────────────────────────────────────

    /// Identifies BlobIds not referenced by any known object or sub-blob.
    ///
    /// Useful for cleaning up blobs detached from all their objects.
    pub fn find_unreferenced_blobs(&self, current_epoch: EpochId) -> ExofsResult<u64> {
        let all_blobs: Vec<BlobId> = REFERENCE_TRACKER.all_blobs();
        let mut freed: u64 = 0;

        for blob_id in all_blobs {
            let rc = BLOB_REFCOUNT.get_count(&blob_id);
            if rc != 0 {
                continue;
            }

            let (create_epoch, _phys_size) = BLOB_REFCOUNT.get_epoch_and_size(&blob_id);

            if is_epoch_pinned(create_epoch) {
                continue;
            }

            match BLOB_REFCOUNT.queue_zero(&blob_id, current_epoch) {
                Ok(_) => {
                    freed = freed.saturating_add(1);
                }
                Err(_) => {}
            }
        }

        Ok(freed)
    }

    // ── Accessors ───────────────────────────────────────────────────────────

    pub fn total_result(&self) -> OrphanResult {
        self.inner.lock().total_result.clone()
    }

    pub fn pass_count(&self) -> u64 {
        self.inner.lock().pass_count
    }

    pub fn reset_stats(&self) {
        let mut g = self.inner.lock();
        g.total_result = OrphanResult::default();
        g.pass_count = 0;
    }
}

// ==============================================================================
// Global instance
// ==============================================================================

/// Global GC orphan collector.
pub static ORPHAN_COLLECTOR: OrphanCollector = OrphanCollector::new();

// ==============================================================================
// Tests
// ==============================================================================

#[cfg(test)]
use crate::fs::exofs::test_support::TestUnwrapExt;
#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::exofs::core::{BlobId, ObjectId};
    use crate::fs::exofs::gc::epoch_scanner::EpochScanSnapshot;

    #[allow(dead_code)]
    fn oid(b: u8) -> ObjectId {
        let mut a = [0u8; 32];
        a[0] = b;
        ObjectId(a)
    }

    #[allow(dead_code)]
    fn bid(b: u8) -> BlobId {
        let mut a = [0u8; 32];
        a[0] = b;
        BlobId(a)
    }

    #[test]
    fn test_empty_scan_no_objects() {
        let collector = OrphanCollector::new();
        let scan = EpochScanSnapshot::empty();
        let result = collector.collect_orphans(&scan, EpochId(5)).test_unwrap();
        assert_eq!(result.objects_analyzed, 0);
        assert_eq!(result.objects_orphaned, 0);
    }

    #[test]
    fn test_orphan_display() {
        let r = OrphanResult {
            objects_analyzed: 10,
            objects_reachable: 7,
            objects_orphaned: 3,
            blobs_orphaned: 5,
            blobs_deferred: 4,
            pinned_skipped: 1,
            bytes_deferred: 4096,
            deferred_full_errs: 0,
            phase_complete: true,
        };
        let s = alloc::format!("{}", r);
        assert!(s.contains("orph_obj=3"));
    }

    #[test]
    fn test_stats_initial() {
        let collector = OrphanCollector::new();
        let t = collector.total_result();
        assert_eq!(t.objects_orphaned, 0);
        assert_eq!(t.blobs_deferred, 0);
    }

    #[test]
    fn test_reset_stats() {
        let collector = OrphanCollector::new();
        // Cannot really increment stats in a unit test without an initialized
        // global REFERENCE_TRACKER, so we just verify reset.
        collector.reset_stats();
        assert_eq!(collector.pass_count(), 0);
    }
}
