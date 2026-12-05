// kernel/src/fs/exofs/gc/reference_tracker.rs
//
// ==============================================================================
// ObjectId -> BlobId Reference Tracker for ExoFS GC
// Ring 0 . no_std . Exo-OS
//
// Maintains the reference graph between logical objects and P-Blobs:
//   ObjectId -> Vec<BlobId>  (direct blobs of an object)
//   BlobId   -> Vec<BlobId>  (sub-blobs: extents, metadata blobs)
//
// Used by the marker to traverse the graph and by cycle_detector.
//
// Compliance:
//   GC-02 : full traversal including sub-blobs
//   RECUR-01 : all traversals are iterative (heap-allocated stack)
//   OOM-02 : try_reserve before every insertion
//   ARITH-02 : checked_add on counters
// ==============================================================================

use alloc::collections::BTreeMap;
use alloc::vec::Vec;
use core::fmt;

use crate::fs::exofs::core::{BlobId, ExofsError, ExofsResult, ObjectId};
use crate::scheduler::sync::spinlock::SpinLock;

// ==============================================================================
// Constants
// ==============================================================================

/// Maximum number of references per object.
pub const MAX_REFS_PER_OBJECT: usize = 64;

/// Maximum number of sub-blobs per blob.
pub const MAX_SUBBLOBS_PER_BLOB: usize = 32;

/// Initial capacity of the reference graph.
pub const REF_GRAPH_INITIAL_CAP: usize = 1024;

// ==============================================================================
// RefGraphStats — tracker statistics
// ==============================================================================

/// Reference graph statistics.
#[derive(Debug, Default, Clone)]
pub struct RefGraphStats {
    /// Number of tracked objects.
    pub objects_tracked: u64,
    /// Total number of registered object->blob references.
    pub obj_blob_refs: u64,
    /// Number of tracked blobs with sub-blobs.
    pub blobs_tracked: u64,
    /// Total number of blob->blob sub-references.
    pub blob_blob_refs: u64,
    /// Reads (traversals) performed.
    pub traversals: u64,
}

impl fmt::Display for RefGraphStats {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "RefGraph[objs={} obj->blob={} blobs={} blob->blob={} traversals={}]",
            self.objects_tracked,
            self.obj_blob_refs,
            self.blobs_tracked,
            self.blob_blob_refs,
            self.traversals,
        )
    }
}

// ==============================================================================
// ReferenceTrackerInner — protected data
// ==============================================================================

struct ReferenceTrackerInner {
    /// Graph: ObjectId -> list of directly referenced BlobIds.
    obj_to_blobs: BTreeMap<ObjectId, Vec<BlobId>>,
    /// Graph: BlobId -> list of sub-BlobIds (extents, meta-blobs).
    blob_to_subs: BTreeMap<BlobId, Vec<BlobId>>,
    /// Statistics.
    stats: RefGraphStats,
}

impl ReferenceTrackerInner {
    #[allow(dead_code)]
    fn new() -> Self {
        Self {
            obj_to_blobs: BTreeMap::new(),
            blob_to_subs: BTreeMap::new(),
            stats: RefGraphStats::default(),
        }
    }
}

// ==============================================================================
// ReferenceTracker — thread-safe facade
// ==============================================================================

/// Reference graph for the GC.
///
/// Thread-safe via SpinLock.
/// DEAD-01: never acquires EPOCH_COMMIT_LOCK.
pub struct ReferenceTracker {
    inner: SpinLock<ReferenceTrackerInner>,
}

impl ReferenceTracker {
    pub const fn new() -> Self {
        Self {
            inner: SpinLock::new(ReferenceTrackerInner {
                obj_to_blobs: BTreeMap::new(),
                blob_to_subs: BTreeMap::new(),
                stats: RefGraphStats {
                    objects_tracked: 0,
                    obj_blob_refs: 0,
                    blobs_tracked: 0,
                    blob_blob_refs: 0,
                    traversals: 0,
                },
            }),
        }
    }

    // ── Registration ─────────────────────────────────────────────────────────

    /// Registers an ObjectId -> BlobId reference.
    ///
    /// OOM-02: try_reserve before push.
    pub fn add_obj_ref(&self, obj: ObjectId, blob: BlobId) -> ExofsResult<()> {
        let mut g = self.inner.lock();
        let refs = g.obj_to_blobs.entry(obj).or_insert_with(Vec::new);

        if refs.len() >= MAX_REFS_PER_OBJECT {
            return Err(ExofsError::Resource);
        }

        refs.try_reserve(1).map_err(|_| ExofsError::NoMemory)?;
        // Avoid duplicates.
        if !refs.contains(&blob) {
            refs.push(blob);
            g.stats.obj_blob_refs = g.stats.obj_blob_refs.saturating_add(1);
            if g.obj_to_blobs.len() as u64 > g.stats.objects_tracked {
                g.stats.objects_tracked = g.obj_to_blobs.len() as u64;
            }
        }
        Ok(())
    }

    /// Registers a BlobId -> sub-BlobId reference.
    ///
    /// OOM-02: try_reserve before push.
    pub fn add_blob_ref(&self, parent: BlobId, child: BlobId) -> ExofsResult<()> {
        let mut g = self.inner.lock();
        let refs = g.blob_to_subs.entry(parent).or_insert_with(Vec::new);

        if refs.len() >= MAX_SUBBLOBS_PER_BLOB {
            return Err(ExofsError::Resource);
        }

        refs.try_reserve(1).map_err(|_| ExofsError::NoMemory)?;
        if !refs.contains(&child) {
            refs.push(child);
            g.stats.blob_blob_refs = g.stats.blob_blob_refs.saturating_add(1);
            if g.blob_to_subs.len() as u64 > g.stats.blobs_tracked {
                g.stats.blobs_tracked = g.blob_to_subs.len() as u64;
            }
        }
        Ok(())
    }

    // ── Deletion ─────────────────────────────────────────────────────────────

    /// Removes all references of an object.
    pub fn remove_obj(&self, obj: &ObjectId) {
        let mut g = self.inner.lock();
        if let Some(refs) = g.obj_to_blobs.remove(obj) {
            g.stats.obj_blob_refs = g.stats.obj_blob_refs.saturating_sub(refs.len() as u64);
        }
    }

    /// Removes all sub-references of a blob.
    pub fn remove_blob(&self, blob: &BlobId) {
        let mut g = self.inner.lock();
        if let Some(refs) = g.blob_to_subs.remove(blob) {
            g.stats.blob_blob_refs = g.stats.blob_blob_refs.saturating_sub(refs.len() as u64);
        }
    }

    // ── Read ─────────────────────────────────────────────────────────────────

    /// Returns BlobIds directly referenced by an ObjectId.
    pub fn get_obj_refs(&self, obj: &ObjectId) -> Vec<BlobId> {
        let mut g = self.inner.lock();
        g.stats.traversals = g.stats.traversals.saturating_add(1);
        g.obj_to_blobs.get(obj).cloned().unwrap_or_default()
    }

    /// Returns the sub-BlobIds of a blob.
    pub fn get_refs(&self, blob: &BlobId) -> Vec<BlobId> {
        let mut g = self.inner.lock();
        g.stats.traversals = g.stats.traversals.saturating_add(1);
        g.blob_to_subs.get(blob).cloned().unwrap_or_default()
    }

    /// Collects all BlobIds reachable from an ObjectId.
    ///
    /// RECUR-01: iterative with heap-allocated stack.
    /// Traverses: obj -> direct blobs -> sub-blobs (transitively).
    pub fn all_reachable_blobs(&self, obj: &ObjectId) -> ExofsResult<Vec<BlobId>> {
        let mut result: Vec<BlobId> = Vec::new();
        // Iterative stack for DFS traversal.
        let mut stack: Vec<BlobId> = Vec::new();
        let mut visited: alloc::collections::BTreeSet<BlobId> = alloc::collections::BTreeSet::new();

        // Seed from the object's direct references.
        let direct = self.get_obj_refs(obj);
        for b in direct {
            if visited.insert(b) {
                stack.try_reserve(1).map_err(|_| ExofsError::NoMemory)?;
                stack.push(b);
            }
        }

        // Iterative traversal (RECUR-01).
        while let Some(current) = stack.pop() {
            result.try_reserve(1).map_err(|_| ExofsError::NoMemory)?;
            result.push(current);

            let children = self.get_refs(&current);
            for child in children {
                if visited.insert(child) {
                    stack.try_reserve(1).map_err(|_| ExofsError::NoMemory)?;
                    stack.push(child);
                }
            }
        }

        Ok(result)
    }

    /// Collects all known roots (ObjectIds).
    pub fn all_objects(&self) -> Vec<ObjectId> {
        self.inner.lock().obj_to_blobs.keys().copied().collect()
    }

    /// Collects all known BlobIds.
    pub fn all_blobs(&self) -> Vec<BlobId> {
        let g = self.inner.lock();
        // Union of direct blobs and blobs with sub-refs.
        let mut blobs: alloc::collections::BTreeSet<BlobId> = alloc::collections::BTreeSet::new();
        for refs in g.obj_to_blobs.values() {
            blobs.extend(refs.iter().copied());
        }
        for (b, subs) in g.blob_to_subs.iter() {
            blobs.insert(*b);
            blobs.extend(subs.iter().copied());
        }
        blobs.into_iter().collect()
    }

    // ── Reset ────────────────────────────────────────────────────────────────

    /// Completely clears the graph (after a GC pass).
    pub fn clear(&self) {
        let mut g = self.inner.lock();
        g.obj_to_blobs.clear();
        g.blob_to_subs.clear();
        g.stats.obj_blob_refs = 0;
        g.stats.blob_blob_refs = 0;
    }

    /// Current statistics.
    pub fn stats(&self) -> RefGraphStats {
        self.inner.lock().stats.clone()
    }

    /// Number of tracked objects.
    pub fn object_count(&self) -> usize {
        self.inner.lock().obj_to_blobs.len()
    }

    /// Number of blobs with sub-references.
    pub fn blob_count(&self) -> usize {
        self.inner.lock().blob_to_subs.len()
    }
}

// ==============================================================================
// Global instance
// ==============================================================================

/// Global reference tracker.
pub static REFERENCE_TRACKER: ReferenceTracker = ReferenceTracker::new();

// ==============================================================================
// Tests
// ==============================================================================

#[cfg(test)]
use crate::fs::exofs::test_support::TestUnwrapExt;
#[cfg(test)]
mod tests {
    use super::*;

    fn oid(b: u8) -> ObjectId {
        let mut arr = [0u8; 32];
        arr[0] = b;
        ObjectId(arr)
    }

    fn bid(b: u8) -> BlobId {
        let mut arr = [0u8; 32];
        arr[0] = b;
        BlobId(arr)
    }

    #[test]
    fn test_add_and_get_obj_ref() {
        let t = ReferenceTracker::new();
        let obj = oid(1);
        let b1 = bid(10);
        let b2 = bid(11);
        t.add_obj_ref(obj, b1).test_unwrap();
        t.add_obj_ref(obj, b2).test_unwrap();
        let refs = t.get_obj_refs(&obj);
        assert_eq!(refs.len(), 2);
    }

    #[test]
    fn test_no_duplicate_obj_refs() {
        let t = ReferenceTracker::new();
        let obj = oid(2);
        let b = bid(20);
        t.add_obj_ref(obj, b).test_unwrap();
        t.add_obj_ref(obj, b).test_unwrap(); // duplicate
        let refs = t.get_obj_refs(&obj);
        assert_eq!(refs.len(), 1);
    }

    #[test]
    fn test_add_blob_ref() {
        let t = ReferenceTracker::new();
        let parent = bid(30);
        let child = bid(31);
        t.add_blob_ref(parent, child).test_unwrap();
        let subs = t.get_refs(&parent);
        assert_eq!(subs.len(), 1);
        assert_eq!(subs[0], child);
    }

    #[test]
    fn test_all_reachable_blobs_chain() {
        let t = ReferenceTracker::new();
        let obj = oid(3);
        let b1 = bid(40);
        let b2 = bid(41);
        let b3 = bid(42);
        t.add_obj_ref(obj, b1).test_unwrap();
        t.add_blob_ref(b1, b2).test_unwrap();
        t.add_blob_ref(b2, b3).test_unwrap();
        let all = t.all_reachable_blobs(&obj).test_unwrap();
        assert_eq!(all.len(), 3);
        assert!(all.contains(&b1));
        assert!(all.contains(&b2));
        assert!(all.contains(&b3));
    }

    #[test]
    fn test_all_reachable_blobs_cycle_safe() {
        // Cycle: b1 -> b2 -> b1 (must not loop infinitely).
        let t = ReferenceTracker::new();
        let obj = oid(4);
        let b1 = bid(50);
        let b2 = bid(51);
        t.add_obj_ref(obj, b1).test_unwrap();
        t.add_blob_ref(b1, b2).test_unwrap();
        t.add_blob_ref(b2, b1).test_unwrap(); // cycle
        let all = t.all_reachable_blobs(&obj).test_unwrap();
        // Must terminate and contain both blobs.
        assert_eq!(all.len(), 2);
    }

    #[test]
    fn test_remove_obj() {
        let t = ReferenceTracker::new();
        let obj = oid(5);
        let b = bid(60);
        t.add_obj_ref(obj, b).test_unwrap();
        t.remove_obj(&obj);
        assert!(t.get_obj_refs(&obj).is_empty());
    }

    #[test]
    fn test_stats() {
        let t = ReferenceTracker::new();
        t.add_obj_ref(oid(6), bid(70)).test_unwrap();
        t.add_obj_ref(oid(6), bid(71)).test_unwrap();
        let s = t.stats();
        assert_eq!(s.obj_blob_refs, 2);
    }
}
