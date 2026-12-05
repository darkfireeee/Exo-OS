// kernel/src/fs/exofs/gc/inline_gc.rs
//
// ==============================================================================
// GC for Inline Objects (data < 512 bytes stored in the ObjectTable)
// Ring 0 . no_std . Exo-OS
//
// LogicalObjects whose data does not exceed INLINE_DATA_THRESHOLD
// do not create a physical Blob: their data is stored directly inside
// the object table entry (inline storage).
//
// This module collects orphaned inline objects — those whose ref_count is 0
// and that are no longer referenced by any valid EpochRoot.
//
// Compliance:
//   GC-07 : never collect an EPOCH_PINNED object
//   RECUR-01 : iterative traversal
//   OOM-02 : try_reserve before push
//   ARITH-02 : saturating_*
//   DAG-01 : no imports from ipc/, process/, arch/
// ==============================================================================

use alloc::collections::BTreeMap;
use alloc::collections::BTreeSet;
use alloc::vec::Vec;
use core::fmt;

use crate::fs::exofs::core::{EpochId, ExofsError, ExofsResult, ObjectId};
use crate::fs::exofs::epoch::epoch_pin::is_epoch_pinned;
use crate::fs::exofs::gc::epoch_scanner::EpochScanSnapshot;
use crate::fs::exofs::gc::gc_metrics::GC_METRICS;
use crate::fs::exofs::gc::gc_state::GC_STATE;
use crate::scheduler::sync::spinlock::SpinLock;

// ==============================================================================
// Constants
// ==============================================================================

/// Maximum inline data size (bytes).
pub const INLINE_DATA_THRESHOLD: usize = 512;

/// Maximum number of inline objects processed per pass.
pub const MAX_INLINE_PER_PASS: usize = 65536;

/// Batch size for inline processing.
pub const INLINE_BATCH_SIZE: usize = 256;

// ==============================================================================
// InlineObjectEntry — entry for an inline object in the registry
// ==============================================================================

/// Entry representing an object with inline storage.
#[derive(Debug, Clone)]
pub struct InlineObjectEntry {
    /// Object identifier.
    pub object_id: ObjectId,
    /// Inline data size (in bytes, <= INLINE_DATA_THRESHOLD).
    pub data_size: u32,
    /// Creation epoch.
    pub create_epoch: EpochId,
    /// Reference count of this inline object.
    ref_count: u32, // Simplified: u32 (not atomic inside the struct).
}

impl InlineObjectEntry {
    /// Creates a new inline entry.
    pub fn new(object_id: ObjectId, data_size: u32, create_epoch: EpochId) -> Self {
        assert!(
            data_size as usize <= INLINE_DATA_THRESHOLD,
            "InlineObjectEntry: data_size {} > INLINE_DATA_THRESHOLD {}",
            data_size,
            INLINE_DATA_THRESHOLD,
        );
        Self {
            object_id,
            data_size,
            create_epoch,
            ref_count: 1,
        }
    }

    /// Current ref_count.
    pub fn ref_count(&self) -> u32 {
        self.ref_count
    }

    /// Is this object collectible (ref_count = 0)?
    pub fn is_collectible(&self) -> bool {
        self.ref_count == 0
    }
}

// ==============================================================================
// InlineGcStats — statistics
// ==============================================================================

/// Inline GC statistics.
#[derive(Debug, Default, Clone)]
pub struct InlineGcStats {
    /// Registered inline objects.
    pub registered: u64,
    /// Removed inline objects.
    pub collected: u64,
    /// Bytes freed.
    pub bytes_freed: u64,
    /// Objects skipped because EPOCH_PINNED (GC-07).
    pub pinned_skipped: u64,
    /// Objects skipped because still referenced.
    pub refcount_skipped: u64,
    /// Passes performed.
    pub passes: u64,
    /// Current number of inline objects.
    pub current_count: u64,
}

impl fmt::Display for InlineGcStats {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "InlineGcStats[reg={} coll={} bytes={} pinned={} rc_skip={} passes={}]",
            self.registered,
            self.collected,
            self.bytes_freed,
            self.pinned_skipped,
            self.refcount_skipped,
            self.passes,
        )
    }
}

// ==============================================================================
// InlineGcResult — pass result
// ==============================================================================

/// Result of an inline GC pass.
#[derive(Debug, Default, Clone)]
pub struct InlineGcResult {
    /// Objects analyzed.
    pub analyzed: u64,
    /// Objects collected (ref_count = 0 + not pinned).
    pub collected: u64,
    /// Bytes freed.
    pub bytes_freed: u64,
    /// Objects skipped because EPOCH_PINNED.
    pub pinned_skipped: u64,
    /// Objects skipped because ref_count > 0.
    pub refcount_skipped: u64,
    /// Phase complete.
    pub phase_complete: bool,
}

impl fmt::Display for InlineGcResult {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "InlineGcResult[analyzed={} collected={} bytes={} pinned={}]",
            self.analyzed, self.collected, self.bytes_freed, self.pinned_skipped,
        )
    }
}

// ==============================================================================
// InlineGcInner — internal state
// ==============================================================================

struct InlineGcInner {
    /// Registry of known inline objects.
    registry: BTreeMap<ObjectId, InlineObjectEntry>,
    /// Cumulative stats.
    stats: InlineGcStats,
}

// ==============================================================================
// InlineGc — thread-safe facade
// ==============================================================================

/// GC manager for inline objects.
pub struct InlineGc {
    inner: SpinLock<InlineGcInner>,
}

impl InlineGc {
    pub const fn new() -> Self {
        Self {
            inner: SpinLock::new(InlineGcInner {
                registry: BTreeMap::new(),
                stats: InlineGcStats {
                    registered: 0,
                    collected: 0,
                    bytes_freed: 0,
                    pinned_skipped: 0,
                    refcount_skipped: 0,
                    passes: 0,
                    current_count: 0,
                },
            }),
        }
    }

    // ── Registry management ──────────────────────────────────────────────────

    /// Registers an inline object.
    ///
    /// OOM-02: implicit try_reserve via BTreeMap (no try_reserve available,
    /// but the registry size is bounded).
    pub fn register(&self, entry: InlineObjectEntry) -> ExofsResult<()> {
        let mut g = self.inner.lock();

        if g.registry.len() >= MAX_INLINE_PER_PASS {
            return Err(ExofsError::Resource);
        }

        let oid = entry.object_id;
        g.registry.insert(oid, entry);
        g.stats.registered = g.stats.registered.saturating_add(1);
        g.stats.current_count = g.registry.len() as u64;

        Ok(())
    }

    /// Increments the ref_count of an inline object.
    pub fn inc_ref(&self, oid: &ObjectId) -> ExofsResult<()> {
        let mut g = self.inner.lock();
        match g.registry.get_mut(oid) {
            Some(entry) => {
                entry.ref_count = entry
                    .ref_count
                    .checked_add(1)
                    .ok_or(ExofsError::InternalError)?;
                Ok(())
            }
            None => Err(ExofsError::BlobNotFound),
        }
    }

    /// Decrements the ref_count of an inline object.
    pub fn dec_ref(&self, oid: &ObjectId) -> ExofsResult<bool> {
        let mut g = self.inner.lock();
        match g.registry.get_mut(oid) {
            Some(entry) => {
                if entry.ref_count == 0 {
                    return Err(ExofsError::RefCountUnderflow);
                }
                entry.ref_count -= 1;
                Ok(entry.ref_count == 0)
            }
            None => Err(ExofsError::BlobNotFound),
        }
    }

    /// Removes an inline object from the registry.
    pub fn remove(&self, oid: &ObjectId) {
        let mut g = self.inner.lock();
        g.registry.remove(oid);
        g.stats.current_count = g.registry.len() as u64;
    }

    // ── Collection phase ─────────────────────────────────────────────────────

    /// Runs a GC pass over inline objects.
    ///
    /// Collects all inline objects with ref_count = 0 that are no longer
    /// referenced in the EpochRoots scan snapshot.
    ///
    /// GC-07: skip objects whose epoch is pinned.
    pub fn collect(&self, scan_snapshot: &EpochScanSnapshot) -> ExofsResult<InlineGcResult> {
        // Set of live ObjectIds (from EpochRoots).
        let reachable: BTreeSet<ObjectId> = scan_snapshot
            .live_objects()
            .map(|ro| ro.object_id)
            .collect();

        let to_collect: Vec<(ObjectId, u32, EpochId)> = {
            let g = self.inner.lock();
            g.registry
                .iter()
                .filter(|(oid, entry)| !reachable.contains(*oid) && entry.is_collectible())
                .map(|(oid, entry)| (*oid, entry.data_size, entry.create_epoch))
                .take(MAX_INLINE_PER_PASS)
                .collect()
        };

        let mut result = InlineGcResult::default();
        result.analyzed = to_collect.len() as u64;

        // RECUR-01: iterative traversal.
        for (oid, data_size, create_epoch) in to_collect {
            // Check live ref_count.
            let rc = {
                let g = self.inner.lock();
                g.registry.get(&oid).map(|e| e.ref_count).unwrap_or(1)
            };

            if rc > 0 {
                result.refcount_skipped = result.refcount_skipped.saturating_add(1);
                continue;
            }

            // GC-07: check if epoch is pinned.
            if is_epoch_pinned(create_epoch) {
                result.pinned_skipped = result.pinned_skipped.saturating_add(1);
                continue;
            }

            // Remove the inline object.
            {
                let mut g = self.inner.lock();
                g.registry.remove(&oid);
                g.stats.collected = g.stats.collected.saturating_add(1);
                g.stats.bytes_freed = g.stats.bytes_freed.saturating_add(data_size as u64);
                g.stats.current_count = g.registry.len() as u64;
            }

            result.collected = result.collected.saturating_add(1);
            result.bytes_freed = result.bytes_freed.saturating_add(data_size as u64);
        }

        result.phase_complete = true;

        // Global metrics.
        GC_METRICS.add_blobs_collected(result.collected);
        GC_METRICS.add_bytes_freed(result.bytes_freed);
        GC_STATE.record_inline_gc(result.collected);

        // Internal stats.
        {
            let mut g = self.inner.lock();
            g.stats.passes = g.stats.passes.saturating_add(1);
            g.stats.pinned_skipped = g.stats.pinned_skipped.saturating_add(result.pinned_skipped);
            g.stats.refcount_skipped = g
                .stats
                .refcount_skipped
                .saturating_add(result.refcount_skipped);
        }

        Ok(result)
    }

    // ── Accessors ───────────────────────────────────────────────────────────

    /// Number of known inline objects.
    pub fn count(&self) -> usize {
        self.inner.lock().registry.len()
    }

    /// Cumulative stats.
    pub fn stats(&self) -> InlineGcStats {
        let g = self.inner.lock();
        let mut s = g.stats.clone();
        s.current_count = g.registry.len() as u64;
        s
    }

    /// Current ref_count of an object.
    pub fn ref_count_of(&self, oid: &ObjectId) -> Option<u32> {
        self.inner.lock().registry.get(oid).map(|e| e.ref_count)
    }

    /// Full reset (new GC pass).
    pub fn clear(&self) {
        let mut g = self.inner.lock();
        g.registry.clear();
        g.stats.current_count = 0;
    }
}

// ==============================================================================
// Global instance
// ==============================================================================

/// Global inline GC.
pub static INLINE_GC: InlineGc = InlineGc::new();

// ==============================================================================
// Tests
// ==============================================================================

#[cfg(test)]
use crate::fs::exofs::test_support::TestUnwrapExt;
#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::exofs::core::ObjectId;
    use crate::fs::exofs::gc::epoch_scanner::EpochScanSnapshot;

    fn oid(b: u8) -> ObjectId {
        let mut a = [0u8; 32];
        a[0] = b;
        ObjectId(a)
    }

    fn entry(b: u8, size: u32) -> InlineObjectEntry {
        let mut e = InlineObjectEntry::new(oid(b), size, EpochId(0));
        e.ref_count = 0; // Orphaned from the start for testing.
        e
    }

    #[test]
    fn test_register_and_count() {
        let gc = InlineGc::new();
        let e = InlineObjectEntry::new(oid(1), 64, EpochId(0));
        gc.register(e).test_unwrap();
        assert_eq!(gc.count(), 1);
    }

    #[test]
    fn test_collect_orphan() {
        let gc = InlineGc::new();
        // Inline object with ref_count = 0.
        gc.register(entry(1, 128)).test_unwrap();

        let snap = EpochScanSnapshot::empty();
        let result = gc.collect(&snap).test_unwrap();
        // ref_count=0 and unreachable -> collected.
        assert_eq!(result.collected, 1);
        assert_eq!(result.bytes_freed, 128);
        assert_eq!(gc.count(), 0);
    }

    #[test]
    fn test_collect_skips_reachable() {
        let gc = InlineGc::new();
        let mut e = InlineObjectEntry::new(oid(2), 64, EpochId(0));
        e.ref_count = 0;
        gc.register(e).test_unwrap();

        // Object oid(2) is in the scan snapshot (reachable).
        let mut snap = EpochScanSnapshot::empty();
        use crate::fs::exofs::core::DiskOffset;
        use crate::fs::exofs::epoch::epoch_slots::EpochSlot;
        use crate::fs::exofs::gc::epoch_scanner::RootObject;
        snap.root_objects.push(RootObject {
            object_id: oid(2),
            disk_offset: DiskOffset::zero(),
            slot: EpochSlot::A,
            epoch_id: EpochId(1),
            is_deleted: false,
        });

        let result = gc.collect(&snap).test_unwrap();
        // Reachable => skipped.
        assert_eq!(result.collected, 0);
        assert_eq!(gc.count(), 1);
    }

    #[test]
    fn test_inc_dec_ref() {
        let gc = InlineGc::new();
        gc.register(InlineObjectEntry::new(oid(3), 32, EpochId(0)))
            .test_unwrap();
        assert_eq!(gc.ref_count_of(&oid(3)), Some(1));

        gc.inc_ref(&oid(3)).test_unwrap();
        assert_eq!(gc.ref_count_of(&oid(3)), Some(2));

        gc.dec_ref(&oid(3)).test_unwrap();
        assert_eq!(gc.ref_count_of(&oid(3)), Some(1));
    }

    #[test]
    fn test_data_size_threshold() {
        // size = 512 is OK.
        let e = InlineObjectEntry::new(oid(5), 512, EpochId(0));
        assert_eq!(e.data_size, 512);
    }
}
