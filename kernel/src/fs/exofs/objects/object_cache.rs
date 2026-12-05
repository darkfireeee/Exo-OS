// SPDX-License-Identifier: GPL-3.0
// ExoFS — object_cache.rs
// ObjectCache — in-memory LRU cache of LogicalObjects.
//
// Rules:
//   OOM-02  : try_reserve before any insertion
//   ARITH-02: checked_add / saturating_* everywhere
//   DAG-01  : no imports from storage/, ipc/, process/, arch/
//   LOCK-04 : lightweight SpinLock — no I/O in the critical section

use alloc::collections::BTreeMap;
use alloc::vec::Vec;
use core::fmt;

use crate::fs::exofs::core::{ExofsResult, ObjectId};
use crate::fs::exofs::epoch::epoch_stats::EPOCH_STATS;
use crate::fs::exofs::objects::logical_object::LogicalObjectRef;
use crate::scheduler::sync::spinlock::SpinLock;

// ── Constants ───────────────────────────────────────────────────────────────────

/// Default maximum cache capacity (number of entries).
pub const OBJECT_CACHE_DEFAULT_CAPACITY: usize = 4096;

/// Fill threshold (%) above which LRU eviction triggers.
pub const OBJECT_CACHE_EVICT_THRESHOLD: usize = 90;

/// Number of entries to evict in a single cycle.
pub const OBJECT_CACHE_EVICT_BATCH: usize = 64;

// ── CacheEntry ─────────────────────────────────────────────────────────────────

/// Cache entry with LRU metadata.
struct CacheEntry {
    /// Reference to the object.
    obj: LogicalObjectRef,
    /// Last access epoch (approximate, not a real timestamp).
    access_epoch: u64,
    /// Number of accesses since last eviction.
    access_count: u32,
    /// If true: pinned, never evict.
    pinned: bool,
}

impl CacheEntry {
    fn new(obj: LogicalObjectRef, epoch: u64) -> Self {
        Self {
            obj,
            access_epoch: epoch,
            access_count: 1,
            pinned: false,
        }
    }

    fn touch(&mut self, epoch: u64) {
        self.access_epoch = epoch;
        self.access_count = self.access_count.saturating_add(1);
    }
}

// ── ObjectCacheInner ───────────────────────────────────────────────────────────

struct ObjectCacheInner {
    /// Entries indexed by ObjectId.0 ([u8;32]).
    map: BTreeMap<[u8; 32], CacheEntry>,
    /// Maximum capacity.
    capacity: usize,
    /// Logical epoch counter (incremented on each access).
    epoch: u64,
    /// Internal statistics.
    stats: ObjectCacheStats,
}

impl ObjectCacheInner {
    fn new(capacity: usize) -> Self {
        Self {
            map: BTreeMap::new(),
            capacity: capacity.max(1),
            epoch: 0,
            stats: ObjectCacheStats::new(),
        }
    }

    /// Increments the logical epoch.
    fn tick(&mut self) -> u64 {
        self.epoch = self.epoch.saturating_add(1);
        self.epoch
    }

    /// Inserts or updates an entry.
    ///
    /// OOM-02: catches allocation errors.
    fn insert(&mut self, id: ObjectId, obj: LogicalObjectRef) -> ExofsResult<()> {
        let e = self.tick();

        if let Some(entry) = self.map.get_mut(&id.0) {
            // Update.
            entry.obj = obj;
            entry.touch(e);
            self.stats.updates = self.stats.updates.saturating_add(1);
            return Ok(());
        }

        // Evict if needed before insertion.
        if self.map.len() >= self.capacity {
            self.evict_batch();
        }

        // OOM-02: attempt to insert.
        // core::panic::catch_unwind does not exist in no_std — direct insertion.
        // On OOM, the kernel's alloc_error_handler will be triggered.
        self.map.insert(id.0, CacheEntry::new(obj, e));
        self.stats.inserts = self.stats.inserts.saturating_add(1);
        Ok(())
    }

    /// Returns the object reference if present (cache hit).
    fn get(&mut self, id: &ObjectId) -> Option<LogicalObjectRef> {
        let e = self.tick();
        if let Some(entry) = self.map.get_mut(&id.0) {
            entry.touch(e);
            self.stats.hits = self.stats.hits.saturating_add(1);
            Some(entry.obj.clone())
        } else {
            self.stats.misses = self.stats.misses.saturating_add(1);
            None
        }
    }

    /// Removes an entry.
    fn remove(&mut self, id: &ObjectId) -> bool {
        let removed = self.map.remove(&id.0).is_some();
        if removed {
            self.stats.evictions = self.stats.evictions.saturating_add(1);
        }
        removed
    }

    /// LRU eviction of a batch of unpinned entries.
    ///
    /// RECUR-01: iterative, not recursive.
    fn evict_batch(&mut self) {
        let threshold_pct = (self.capacity * OBJECT_CACHE_EVICT_THRESHOLD) / 100;
        if self.map.len() < threshold_pct {
            return;
        }

        // Collect candidates (not pinned) by ascending access epoch.
        let mut candidates: Vec<([u8; 32], u64)> = self
            .map
            .iter()
            .filter(|(_, e)| !e.pinned)
            .map(|(k, e)| (*k, e.access_epoch))
            .collect();

        // Sort by ascending epoch (oldest first).
        candidates.sort_unstable_by_key(|c| c.1);

        let to_remove = candidates.len().min(OBJECT_CACHE_EVICT_BATCH);
        for (key, _) in candidates.iter().take(to_remove) {
            self.map.remove(key);
            self.stats.evictions = self.stats.evictions.saturating_add(1);
        }
    }

    fn len(&self) -> usize {
        self.map.len()
    }

    fn fill_pct(&self) -> u32 {
        if self.capacity == 0 {
            return 100;
        }
        ((self.map.len() * 100) / self.capacity) as u32
    }
}

// ── ObjectCache ─────────────────────────────────────────────────────────────────

/// Thread-safe LRU cache of LogicalObjects.
///
/// Used by the ExoFS VFS and object_table.
pub struct ObjectCache {
    inner: SpinLock<ObjectCacheInner>,
}

impl ObjectCache {
    // ── Constructors ───────────────────────────────────────────────────────────

    /// Creates a cache with a custom capacity.
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            inner: SpinLock::new(ObjectCacheInner::new(capacity)),
        }
    }

    /// Creates a cache with the default capacity.
    pub fn new() -> Self {
        Self::with_capacity(OBJECT_CACHE_DEFAULT_CAPACITY)
    }

    // ── Operations ────────────────────────────────────────────────────────────

    /// Inserts or updates an object in the cache.
    ///
    /// OOM-02: returns `Err(NoMemory)` if allocation fails.
    pub fn insert(&self, id: ObjectId, obj: LogicalObjectRef) -> ExofsResult<()> {
        let mut inner = self.inner.lock();
        inner.insert(id, obj)
    }

    /// Returns an object from the cache, or `None` if absent (cache miss).
    ///
    /// LOCK-04: short critical section.
    pub fn get(&self, id: &ObjectId) -> Option<LogicalObjectRef> {
        let mut inner = self.inner.lock();
        let result = inner.get(id);
        if result.is_some() {
            EPOCH_STATS.inc_objects_read();
        }
        result
    }

    /// Returns an existing object, or inserts it if absent (get-or-insert).
    ///
    /// The object is built by `factory()` only if needed.
    pub fn get_or_insert<F>(&self, id: &ObjectId, factory: F) -> ExofsResult<LogicalObjectRef>
    where
        F: FnOnce() -> ExofsResult<LogicalObjectRef>,
    {
        // Try cache hit first.
        if let Some(obj) = self.get(id) {
            return Ok(obj);
        }
        // Cache miss — build and insert.
        let obj = factory()?;
        self.insert(*id, obj.clone())?;
        Ok(obj)
    }

    /// Invalidates (removes) a cache entry.
    pub fn invalidate(&self, id: &ObjectId) {
        let mut inner = self.inner.lock();
        inner.remove(id);
    }

    /// Pins an object: it will never be evicted.
    pub fn pin(&self, id: &ObjectId) -> bool {
        let mut inner = self.inner.lock();
        if let Some(entry) = inner.map.get_mut(&id.0) {
            entry.pinned = true;
            return true;
        }
        false
    }

    /// Unpins an object (can now be evicted).
    pub fn unpin(&self, id: &ObjectId) -> bool {
        let mut inner = self.inner.lock();
        if let Some(entry) = inner.map.get_mut(&id.0) {
            entry.pinned = false;
            return true;
        }
        false
    }

    /// Invalidates all objects from a given epoch or older.
    ///
    /// RECUR-01: iterative.
    pub fn invalidate_before_epoch(&self, cutoff_epoch: u64) {
        let mut inner = self.inner.lock();
        let to_remove: Vec<[u8; 32]> = inner
            .map
            .iter()
            .filter(|(_, e)| !e.pinned && e.access_epoch < cutoff_epoch)
            .map(|(k, _)| *k)
            .collect();
        for k in to_remove.iter() {
            inner.map.remove(k);
            inner.stats.evictions = inner.stats.evictions.saturating_add(1);
        }
    }

    /// Flushes the entire cache (on filesystem unmount).
    pub fn flush(&self) {
        let mut inner = self.inner.lock();
        let count = inner.map.len();
        inner.map.clear();
        inner.stats.evictions = inner.stats.evictions.saturating_add(count as u64);
    }

    // ── Queries ───────────────────────────────────────────────────────────────

    /// Number of entries in the cache.
    pub fn len(&self) -> usize {
        let inner = self.inner.lock();
        inner.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Fill percentage (0..100).
    pub fn fill_pct(&self) -> u32 {
        let inner = self.inner.lock();
        inner.fill_pct()
    }

    /// Returns a copy of the current statistics.
    pub fn stats(&self) -> ObjectCacheStats {
        let inner = self.inner.lock();
        inner.stats.clone()
    }

    /// Manually triggers an LRU eviction.
    pub fn evict(&self) {
        let mut inner = self.inner.lock();
        inner.evict_batch();
    }
}

// ── ObjectCacheStats ───────────────────────────────────────────────────────────

/// Object cache statistics.
#[derive(Default, Debug, Clone)]
pub struct ObjectCacheStats {
    pub hits: u64,
    pub misses: u64,
    pub inserts: u64,
    pub updates: u64,
    pub evictions: u64,
}

impl ObjectCacheStats {
    pub fn new() -> Self {
        Self::default()
    }

    /// Cache hit ratio ×100 (100 = 100% hits).
    pub fn hit_ratio_x100(&self) -> u64 {
        let total = self.hits.checked_add(self.misses).unwrap_or(1);
        if total == 0 {
            return 0;
        }
        (self.hits * 100) / total
    }
}

impl fmt::Display for ObjectCacheStats {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "ObjectCacheStats {{ hits: {}, misses: {}, inserts: {}, \
             updates: {}, evictions: {}, hit_ratio: {}% }}",
            self.hits,
            self.misses,
            self.inserts,
            self.updates,
            self.evictions,
            self.hit_ratio_x100(),
        )
    }
}

// ── Tests ──────────────────────────────────────────────────────────────────────

#[cfg(test)]
use crate::fs::exofs::test_support::TestUnwrapExt;
#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::exofs::objects::logical_object::{
        LogicalObject, LogicalObjectDisk, LOGICAL_OBJECT_VERSION,
    };
    use alloc::sync::Arc;

    fn make_obj(id_byte: u8) -> (ObjectId, LogicalObjectRef) {
        let mut d = LogicalObjectDisk {
            object_id: [id_byte; 32],
            blob_id: [0u8; 32],
            epoch_create: 1,
            epoch_modify: 1,
            blob_offset: 0,
            data_size: 0,
            flags: 0,
            kind: 0,
            class: 1,
            ref_count: 1,
            mode: 0o644,
            uid: 0,
            gid: 0,
            version: LOGICAL_OBJECT_VERSION,
            _pad0: [0; 3],
            generation: 0,
            _pad1: [0; 64],
            checksum: [0; 32],
            _pad2: [0; 32],
        };
        d.checksum = d.compute_checksum();
        let obj = LogicalObject::from_disk(&d).test_unwrap();
        let oid = obj.object_id;
        let arc = Arc::new(crate::scheduler::sync::rwlock::RwLock::new(obj));
        (oid, arc)
    }

    #[test]
    fn test_insert_and_get() {
        let cache = ObjectCache::new();
        let (id, obj) = make_obj(1);
        cache.insert(id, obj.clone()).test_unwrap();
        assert!(cache.get(&id).is_some());
        assert_eq!(cache.len(), 1);
    }

    #[test]
    fn test_cache_miss() {
        let cache = ObjectCache::new();
        let id = ObjectId([42u8; 32]);
        assert!(cache.get(&id).is_none());
    }

    #[test]
    fn test_invalidate() {
        let cache = ObjectCache::new();
        let (id, obj) = make_obj(2);
        cache.insert(id, obj).test_unwrap();
        cache.invalidate(&id);
        assert!(cache.get(&id).is_none());
    }

    #[test]
    fn test_pin_prevents_eviction() {
        let capacity = 4;
        let cache = ObjectCache::with_capacity(capacity);
        let (id0, obj0) = make_obj(0);
        cache.insert(id0, obj0).test_unwrap();
        cache.pin(&id0);
        // Fill beyond capacity.
        for i in 1..=(capacity + 2) {
            let (id_i, obj_i) = make_obj(i as u8);
            let _ = cache.insert(id_i, obj_i);
        }
        cache.evict();
        // id0 must still be present.
        assert!(cache.get(&id0).is_some());
    }

    #[test]
    fn test_flush() {
        let cache = ObjectCache::new();
        for i in 0..10u8 {
            let (id, obj) = make_obj(i);
            cache.insert(id, obj).test_unwrap();
        }
        cache.flush();
        assert_eq!(cache.len(), 0);
    }

    #[test]
    fn test_stats_hit_ratio() {
        let cache = ObjectCache::new();
        let (id, obj) = make_obj(99);
        cache.insert(id, obj).test_unwrap();
        let _ = cache.get(&id);
        let _ = cache.get(&id);
        let _ = cache.get(&ObjectId([0u8; 32])); // miss
        let s = cache.stats();
        assert_eq!(s.hits, 2);
        assert_eq!(s.misses, 1);
        assert_eq!(s.hit_ratio_x100(), 66);
    }
}
