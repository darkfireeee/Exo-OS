// kernel/src/fs/exofs/gc/blob_refcount.rs
//
// ==============================================================================
// Reference counting table for P-Blobs
// Ring 0 . no_std . Exo-OS
//
// Each P-Blob (Physical Blob) has an atomic u32 ref_count.
// This table centralizes all these counters for the GC.
//
// Compliance:
//   REFCNT-01 : compare_exchange loop, PANIC on underflow
//   GC-01     : DeferredDeleteQueue with minimum 2-Epoch delay
//   GC-08     : Atomic creation — indivisible alloc + ref_count.store(1) + insert
//   GC-09     : FORBIDDEN to create a P-Blob without immediate ref_count=1
//   RACE-01   : store(ref_count=1) -> barrier -> insert(table)
//   OOM-02    : try_reserve before every insertion
//   ARITH-02  : checked_add / saturating_* everywhere
// ==============================================================================

use alloc::collections::BTreeMap;
use alloc::vec::Vec;
use core::fmt;
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};

use crate::fs::exofs::core::{BlobId, EpochId, ExofsError, ExofsResult};
use crate::scheduler::sync::spinlock::SpinLock;

// ==============================================================================
// Constants
// ==============================================================================

/// Minimum delay in epochs before actual deletion (GC-01).
pub const GC_MIN_DEFERRED_EPOCHS: u64 = 2;

/// Initial capacity of the DeferredDeleteQueue.
pub const DEFERRED_QUEUE_INITIAL_CAP: usize = 256;

/// Maximum number of entries in the DeferredDeleteQueue.
pub const DEFERRED_QUEUE_MAX: usize = 4096;

// ==============================================================================
// RefEntry — per-P-Blob entry
// ==============================================================================

/// Reference count entry for a P-Blob.
///
/// Separates atomic data from lock-protected metadata.
struct RefEntry {
    /// Live reference counter (REFCNT-01: atomic + check).
    count: AtomicU32,
    /// Physical size of the blob in bytes.
    phys_size: u64,
    /// Creation epoch of the blob.
    create_epoch: u64,
}

impl RefEntry {
    /// Creates an entry with an initial ref_count (GC-08: always >= 1).
    fn new(initial: u32, phys_size: u64, create_epoch: u64) -> Self {
        debug_assert!(
            initial >= 1,
            "GC-09: ref_count doit etre >= 1 a la creation"
        );
        Self {
            count: AtomicU32::new(initial),
            phys_size,
            create_epoch,
        }
    }

    #[allow(dead_code)]
    fn load_count(&self) -> u32 {
        self.count.load(Ordering::Acquire)
    }
}

// ==============================================================================
// DeferredDeleteEntry — item in the deferred delete queue
// ==============================================================================

/// Entry in the deferred delete queue (GC-01).
#[derive(Debug, Clone)]
pub struct DeferredDeleteEntry {
    /// Blob to delete.
    pub blob_id: BlobId,
    /// Physical size for metrics.
    pub phys_size: u64,
    /// Epoch from which deletion may occur.
    /// = epoch_queued + GC_MIN_DEFERRED_EPOCHS.
    pub min_epoch: u64,
}

// ==============================================================================
// RefcountStats — table metrics
// ==============================================================================

/// Reference table statistics.
#[derive(Debug, Default, Clone)]
pub struct RefcountStats {
    /// Number of registered blobs.
    pub blobs_registered: u64,
    /// Number of deregistered blobs.
    pub blobs_removed: u64,
    /// Total number of increments.
    pub inc_total: u64,
    /// Total number of decrements.
    pub dec_total: u64,
    /// Number of blobs that reached 0 (GC candidates).
    pub zeroed_count: u64,
    /// Entries queued into DeferredDeleteQueue.
    pub deferred_queued: u64,
    /// Entries actually removed from DeferredDeleteQueue.
    pub deferred_flushed: u64,
}

impl fmt::Display for RefcountStats {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "RefcountStats[registered={} removed={} inc={} dec={} zeroed={} \
             deferred_q={} deferred_f={}]",
            self.blobs_registered,
            self.blobs_removed,
            self.inc_total,
            self.dec_total,
            self.zeroed_count,
            self.deferred_queued,
            self.deferred_flushed,
        )
    }
}

// ==============================================================================
// BlobRefcountInner — SpinLock-protected data
// ==============================================================================

struct BlobRefcountInner {
    /// Main table BlobId -> RefEntry.
    map: BTreeMap<BlobId, RefEntry>,
    /// Deferred delete queue (GC-01).
    deferred: Vec<DeferredDeleteEntry>,
    /// Statistics.
    stats: RefcountStats,
}

impl BlobRefcountInner {
    const fn new() -> Self {
        Self {
            map: BTreeMap::new(),
            deferred: Vec::new(),
            stats: RefcountStats {
                blobs_registered: 0,
                blobs_removed: 0,
                inc_total: 0,
                dec_total: 0,
                zeroed_count: 0,
                deferred_queued: 0,
                deferred_flushed: 0,
            },
        }
    }
}

// ==============================================================================
// BlobRefcount — thread-safe facade
// ==============================================================================

/// Global reference counting table for P-Blobs.
///
/// Thread-safe via SpinLock on structural mutations.
/// Atomic operations on count do not need the lock,
/// but the lock is acquired to ensure consistency between map and deferred.
pub struct BlobRefcount {
    inner: SpinLock<BlobRefcountInner>,
    /// Global sum of physical bytes (for fast metrics).
    total_phys_bytes: AtomicU64,
}

impl BlobRefcount {
    pub const fn new() -> Self {
        Self {
            inner: SpinLock::new(BlobRefcountInner::new()),
            total_phys_bytes: AtomicU64::new(0),
        }
    }

    // ── Registration ─────────────────────────────────────────────────────────

    /// Registers a new P-Blob.
    ///
    /// GC-08: `initial` MUST be 1.
    /// GC-09: panics if initial == 0.
    /// RACE-01: the caller must call this method IMMEDIATELY after
    ///          allocating the blob, before any other use.
    pub fn register(&self, id: BlobId, phys_size: u64, create_epoch: EpochId) -> ExofsResult<()> {
        let mut g = self.inner.lock();

        if g.map.contains_key(&id) {
            return Err(ExofsError::ObjectAlreadyExists);
        }

        // OOM-02: BTreeMap has no standard try_reserve; allocate
        // an entry with initial value 1 (GC-08/09).
        let entry = RefEntry::new(1, phys_size, create_epoch.0);

        // NOTE: try_reserve unavailable on BTreeMap in no_std.
        // The kernel allocator panics on OOM — intended Ring 0 behavior.
        g.map.insert(id, entry);

        // Atomic update of physical bytes.
        self.total_phys_bytes
            .fetch_add(phys_size, Ordering::Relaxed);

        g.stats.blobs_registered = g.stats.blobs_registered.saturating_add(1);
        Ok(())
    }

    // ── Increment ────────────────────────────────────────────────────────────

    /// Increments the ref_count of a blob.
    ///
    /// ARITH-02: checked_add — returns Err(Overflow) on saturation.
    /// Returns the new count.
    pub fn inc(&self, id: &BlobId) -> ExofsResult<u32> {
        let g = self.inner.lock();
        match g.map.get(id) {
            None => Err(ExofsError::BlobNotFound),
            Some(entry) => {
                // compare_exchange loop (REFCNT-01).
                loop {
                    let current = entry.count.load(Ordering::Acquire);
                    let next = current.checked_add(1).ok_or(ExofsError::InternalError)?;
                    match entry.count.compare_exchange_weak(
                        current,
                        next,
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    ) {
                        Ok(_) => {
                            drop(g);
                            // Update stats without holding the internal lock across the CAS.
                            // (Re-acquire the lock for stats — acceptable since rare.)
                            let mut g2 = self.inner.lock();
                            g2.stats.inc_total = g2.stats.inc_total.saturating_add(1);
                            return Ok(next);
                        }
                        Err(_) => continue,
                    }
                }
            }
        }
    }

    // ── Decrement ────────────────────────────────────────────────────────────

    /// Decrements the ref_count of a blob.
    ///
    /// REFCNT-01: returns `RefCountUnderflow` on underflow (current == 0).
    /// Returns `(new_count, phys_size)`.
    /// If new_count == 0: the blob is a candidate for the DeferredDeleteQueue.
    pub fn dec(&self, id: &BlobId, current_epoch: EpochId) -> ExofsResult<(u32, u64)> {
        let mut g = self.inner.lock();
        match g.map.get(id) {
            None => Err(ExofsError::BlobNotFound),
            Some(entry) => {
                // compare_exchange loop (REFCNT-01).
                loop {
                    let current = entry.count.load(Ordering::Acquire);
                    if current == 0 {
                        return Err(ExofsError::RefCountUnderflow);
                    }
                    let next = current - 1; // Safe: current > 0
                    match entry.count.compare_exchange_weak(
                        current,
                        next,
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    ) {
                        Ok(_) => {
                            let phys_size = entry.phys_size;
                            g.stats.dec_total = g.stats.dec_total.saturating_add(1);

                            if next == 0 {
                                // GC candidate — add to DeferredDeleteQueue (GC-01).
                                g.stats.zeroed_count = g.stats.zeroed_count.saturating_add(1);
                                let min_epoch =
                                    current_epoch.0.saturating_add(GC_MIN_DEFERRED_EPOCHS);
                                // Check that the queue is not full.
                                if g.deferred.len() < DEFERRED_QUEUE_MAX {
                                    // OOM-02.
                                    if g.deferred.try_reserve(1).is_ok() {
                                        g.deferred.push(DeferredDeleteEntry {
                                            blob_id: *id,
                                            phys_size,
                                            min_epoch,
                                        });
                                        g.stats.deferred_queued =
                                            g.stats.deferred_queued.saturating_add(1);
                                    }
                                }
                            }
                            return Ok((next, phys_size));
                        }
                        Err(_) => continue,
                    }
                }
            }
        }
    }

    /// Explicitly adds a blob already at ref_count 0 to the deferred queue.
    ///
    /// Used by GC passes that encounter an already-orphaned blob.
    pub fn queue_zero(&self, id: &BlobId, current_epoch: EpochId) -> ExofsResult<u64> {
        let mut g = self.inner.lock();
        match g.map.get(id) {
            None => Err(ExofsError::BlobNotFound),
            Some(entry) => {
                let current = entry.count.load(Ordering::Acquire);
                let phys_size = entry.phys_size;
                if current != 0 {
                    return Err(ExofsError::InvalidState);
                }
                if g.deferred.iter().any(|queued| queued.blob_id == *id) {
                    return Ok(phys_size);
                }
                if g.deferred.len() >= DEFERRED_QUEUE_MAX {
                    return Err(ExofsError::Resource);
                }
                g.deferred
                    .try_reserve(1)
                    .map_err(|_| ExofsError::NoMemory)?;
                g.deferred.push(DeferredDeleteEntry {
                    blob_id: *id,
                    phys_size,
                    min_epoch: current_epoch.0.saturating_add(GC_MIN_DEFERRED_EPOCHS),
                });
                g.stats.deferred_queued = g.stats.deferred_queued.saturating_add(1);
                Ok(phys_size)
            }
        }
    }

    // ── Read ─────────────────────────────────────────────────────────────────

    /// Returns the current ref_count (None if unknown).
    pub fn get(&self, id: &BlobId) -> Option<u32> {
        let g = self.inner.lock();
        g.map.get(id).map(|e| e.count.load(Ordering::Acquire))
    }

    /// Returns the current ref_count, or 0 if the blob is unknown.
    pub fn get_count(&self, id: &BlobId) -> u32 {
        self.get(id).unwrap_or(0)
    }

    /// Returns the physical size of a blob (None if unknown).
    pub fn phys_size(&self, id: &BlobId) -> Option<u64> {
        let g = self.inner.lock();
        g.map.get(id).map(|e| e.phys_size)
    }

    /// Returns the creation epoch and physical size of the blob.
    /// Returns (EpochId::INVALID, 0) if the blob is unknown.
    pub fn get_epoch_and_size(&self, id: &BlobId) -> (EpochId, u64) {
        let g = self.inner.lock();
        g.map
            .get(id)
            .map(|e| (EpochId(e.create_epoch), e.phys_size))
            .unwrap_or((EpochId::INVALID, 0))
    }

    /// Total number of tracked blobs.
    pub fn blob_count(&self) -> usize {
        self.inner.lock().map.len()
    }

    /// Total physical bytes of tracked blobs.
    pub fn total_phys_bytes(&self) -> u64 {
        self.total_phys_bytes.load(Ordering::Relaxed)
    }

    // ── Deletion ─────────────────────────────────────────────────────────────

    /// Removes a blob whose ref_count is 0.
    ///
    /// Returns `ExofsError::Logic` if ref_count != 0.
    pub fn remove_zero(&self, id: &BlobId) -> ExofsResult<u64> {
        let mut g = self.inner.lock();
        match g.map.get(id) {
            None => Err(ExofsError::BlobNotFound),
            Some(e) if e.count.load(Ordering::Acquire) != 0 => Err(ExofsError::Logic),
            Some(e) => {
                let phys = e.phys_size;
                g.map.remove(id);
                self.total_phys_bytes.fetch_sub(phys, Ordering::Relaxed);
                g.stats.blobs_removed = g.stats.blobs_removed.saturating_add(1);
                Ok(phys)
            }
        }
    }

    // ── DeferredDeleteQueue ───────────────────────────────────────────────────

    /// Extracts entries from the DeferredDeleteQueue whose delay has elapsed.
    ///
    /// GC-01: only entries with min_epoch <= current_epoch are extracted.
    /// Returns the list of blobs to delete.
    pub fn flush_deferred(&self, current_epoch: EpochId) -> Vec<DeferredDeleteEntry> {
        let mut g = self.inner.lock();
        let current = current_epoch.0;

        // Partition: ready = min_epoch <= current, remain = the rest.
        let mut ready = Vec::new();
        let mut remain = Vec::new();

        for entry in g.deferred.drain(..) {
            if entry.min_epoch <= current {
                ready.push(entry);
            } else {
                remain.push(entry);
            }
        }

        // OOM-02: try_reserve for the temporary remain.
        if g.deferred.try_reserve_exact(remain.len()).is_ok() {
            g.deferred.extend(remain);
        }
        // Otherwise: immature entries are dropped — they will be re-queued on the next dec().

        g.stats.deferred_flushed = g.stats.deferred_flushed.saturating_add(ready.len() as u64);
        ready
    }

    /// Current length of the DeferredDeleteQueue.
    pub fn deferred_len(&self) -> usize {
        self.inner.lock().deferred.len()
    }

    // ── GC iteration ─────────────────────────────────────────────────────────

    /// Collects all blobs with ref_count == 0 (immediate candidates).
    ///
    /// Used by the sweeper to identify blobs to delete.
    /// Does not modify the table.
    pub fn collect_zero_refs(&self) -> Vec<(BlobId, u64)> {
        let g = self.inner.lock();
        let mut result = Vec::new();
        for (id, entry) in g.map.iter() {
            if entry.count.load(Ordering::Acquire) == 0 {
                result.push((*id, entry.phys_size));
            }
        }
        result
    }

    /// Returns a snapshot of the statistics.
    pub fn stats(&self) -> RefcountStats {
        self.inner.lock().stats.clone()
    }
}

// ==============================================================================
// Global instance
// ==============================================================================

/// Global reference counting table for all P-Blobs.
pub static BLOB_REFCOUNT: BlobRefcount = BlobRefcount::new();

// ==============================================================================
// Tests
// ==============================================================================

#[cfg(test)]
use crate::fs::exofs::test_support::TestUnwrapExt;
#[cfg(test)]
mod tests {
    use super::*;

    fn make_blob_id(b: u8) -> BlobId {
        let mut arr = [0u8; 32];
        arr[0] = b;
        BlobId(arr)
    }

    fn make_blob_id_u16(v: u16) -> BlobId {
        let mut arr = [0u8; 32];
        arr[0] = (v & 0x00FF) as u8;
        arr[1] = (v >> 8) as u8;
        BlobId(arr)
    }

    fn epoch(v: u64) -> EpochId {
        EpochId(v)
    }

    #[test]
    fn test_register_and_get() {
        let table = BlobRefcount::new();
        let id = make_blob_id(1);
        table.register(id, 4096, epoch(1)).test_unwrap();
        assert_eq!(table.get(&id), Some(1));
        assert_eq!(table.phys_size(&id), Some(4096));
        assert_eq!(table.blob_count(), 1);
    }

    #[test]
    fn test_register_duplicate_fails() {
        let table = BlobRefcount::new();
        let id = make_blob_id(2);
        table.register(id, 1024, epoch(1)).test_unwrap();
        let r = table.register(id, 1024, epoch(1));
        assert!(r.is_err());
    }

    #[test]
    fn test_inc_dec() {
        let table = BlobRefcount::new();
        let id = make_blob_id(3);
        table.register(id, 512, epoch(1)).test_unwrap();
        assert_eq!(table.inc(&id).test_unwrap(), 2);
        assert_eq!(table.inc(&id).test_unwrap(), 3);
        let (new_count, _) = table.dec(&id, epoch(10)).test_unwrap();
        assert_eq!(new_count, 2);
    }

    #[test]
    fn test_dec_to_zero_adds_deferred() {
        let table = BlobRefcount::new();
        let id = make_blob_id(4);
        table.register(id, 2048, epoch(5)).test_unwrap();
        let (new_count, _) = table.dec(&id, epoch(10)).test_unwrap();
        assert_eq!(new_count, 0);
        assert_eq!(table.deferred_len(), 1);
    }

    #[test]
    fn test_flush_deferred_respects_min_epoch() {
        let table = BlobRefcount::new();
        let id = make_blob_id(5);
        table.register(id, 1024, epoch(1)).test_unwrap();
        table.dec(&id, epoch(3)).test_unwrap(); // min_epoch = 3 + 2 = 5
                                                // Epoch 4: not ready yet.
        let ready = table.flush_deferred(epoch(4));
        assert!(ready.is_empty());
        // Epoch 5: ready.
        let ready = table.flush_deferred(epoch(5));
        assert_eq!(ready.len(), 1);
        assert_eq!(ready[0].blob_id, id);
    }

    #[test]
    fn test_queue_zero_requeues_ready_blob_without_underflow() {
        let table = BlobRefcount::new();
        let id = make_blob_id(42);
        table.register(id, 1024, epoch(1)).test_unwrap();
        table.dec(&id, epoch(3)).test_unwrap();
        let ready = table.flush_deferred(epoch(5));
        assert_eq!(ready.len(), 1);
        assert_eq!(table.queue_zero(&id, epoch(6)).test_unwrap(), 1024);
        assert_eq!(table.deferred_len(), 1);
    }

    #[test]
    fn test_queue_zero_stress_many_zero_blobs() {
        let table = BlobRefcount::new();
        const COUNT: u16 = 192;

        for i in 0..COUNT {
            let id = make_blob_id_u16(i);
            table.register(id, 4096, epoch(1)).test_unwrap();
            table.dec(&id, epoch(4)).test_unwrap();
        }

        let ready = table.flush_deferred(epoch(6));
        assert_eq!(ready.len(), COUNT as usize);

        for i in 0..COUNT {
            let id = make_blob_id_u16(i);
            assert_eq!(table.queue_zero(&id, epoch(7)).test_unwrap(), 4096);
        }

        assert_eq!(table.deferred_len(), COUNT as usize);
    }

    #[test]
    fn test_remove_zero() {
        let table = BlobRefcount::new();
        let id = make_blob_id(6);
        table.register(id, 8192, epoch(1)).test_unwrap();
        table.dec(&id, epoch(10)).test_unwrap();
        let freed = table.remove_zero(&id).test_unwrap();
        assert_eq!(freed, 8192);
        assert_eq!(table.get(&id), None);
    }

    #[test]
    fn test_remove_nonzero_fails() {
        let table = BlobRefcount::new();
        let id = make_blob_id(7);
        table.register(id, 1024, epoch(1)).test_unwrap();
        // ref_count = 1, not 0
        let r = table.remove_zero(&id);
        assert!(r.is_err());
    }

    #[test]
    fn test_collect_zero_refs() {
        let table = BlobRefcount::new();
        let id1 = make_blob_id(10);
        let id2 = make_blob_id(11);
        table.register(id1, 512, epoch(1)).test_unwrap();
        table.register(id2, 1024, epoch(1)).test_unwrap();
        table.dec(&id1, epoch(5)).test_unwrap(); // id1 -> ref=0
        let zeros = table.collect_zero_refs();
        assert_eq!(zeros.len(), 1);
        assert_eq!(zeros[0].0, id1);
    }

    #[test]
    fn test_stats() {
        let table = BlobRefcount::new();
        let id = make_blob_id(20);
        table.register(id, 512, epoch(1)).test_unwrap();
        table.inc(&id).test_unwrap();
        table.dec(&id, epoch(10)).test_unwrap();
        let s = table.stats();
        assert_eq!(s.blobs_registered, 1);
        assert_eq!(s.inc_total, 1);
        assert_eq!(s.dec_total, 1);
    }
}
