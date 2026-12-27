//! The object store: reservations, publications and removals, one at a time.

use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};

use crate::fs::exofs::core::{BlobId, ExofsError, ExofsResult};
use crate::scheduler::sync::spinlock::SpinLock;

#[cfg(test)]
use crate::fs::exofs::test_support::TestUnwrapExt;
use super::extents::{
    ActiveWrite, FreeExtent, ObjectStoreInner, PersistedBlobMapping, PublishOutcome,
    merge_free_extents_vec,
};
#[cfg(test)]
use super::load::{CATALOG_LOADED, CATALOG_LOAD_FAILED};
#[cfg(test)]
use super::persist::PERSIST_LOCK;
use super::write::BlobWrite;
use super::zones::{
    DiskGeometry, blocks_for, current_disk_heap_end_lba, data_lba_start, reserved_zone_occupied,
    system_reserve, zero_pending_marker_for_lba,
};

static NEXT_ACTIVE_WRITE_ID: AtomicU64 = AtomicU64::new(1);

pub struct ObjectStore {
    pub(super) inner: SpinLock<ObjectStoreInner>,
}

pub static OBJECT_STORE: ObjectStore = ObjectStore::new_const();

impl ObjectStore {
    pub const fn new_const() -> Self {
        Self {
            inner: SpinLock::new(ObjectStoreInner::new()),
        }
    }

    pub fn is_reserved_zone_occupied(&self, lba: u64, count: u64) -> bool {
        let inner = self.inner.lock();
        reserved_zone_occupied(&inner, lba, count)
    }

    pub fn lookup(&self, blob_id: &BlobId) -> Option<PersistedBlobMapping> {
        self.inner.lock().map.get(blob_id).copied()
    }

    pub fn persisted_size(&self, blob_id: &BlobId) -> Option<u64> {
        self.lookup(blob_id).map(|mapping| mapping.size_bytes)
    }

    /// Registers one write per blob and returns the first id; the others follow.
    pub(super) fn begin_writes(&self, blobs: &[BlobId]) -> ExofsResult<u64> {
        let mut inner = self.inner.lock();
        inner
            .active_writes
            .try_reserve(blobs.len())
            .map_err(|_| ExofsError::NoMemory)?;
        // Taken under the lock: the list stays sorted by id.
        let first = NEXT_ACTIVE_WRITE_ID.fetch_add(blobs.len() as u64, Ordering::Relaxed);
        for (i, blob_id) in blobs.iter().enumerate() {
            inner.active_writes.push(ActiveWrite {
                id: first + i as u64,
                blob_id: *blob_id,
                extent: FreeExtent {
                    base_lba: 0,
                    blocks: 0,
                },
                cancelled: false,
            });
        }
        Ok(first)
    }

    /// Forgets the writes `first..first + count`, giving back the blocks they still hold.
    pub(super) fn end_writes(&self, first: u64, count: u64) {
        let mut inner = self.inner.lock();
        for id in first..first.saturating_add(count) {
            if let Some(idx) = inner.active_index(id) {
                inner.return_blocks(idx);
            }
        }
        inner
            .active_writes
            .retain(|w| w.id < first || w.id - first >= count);
    }

    /// Gives back the blocks of these writes, which stay registered.
    pub(super) fn release_reservations(&self, writes: impl Iterator<Item = u64>) {
        let mut inner = self.inner.lock();
        for id in writes {
            if let Some(idx) = inner.active_index(id) {
                inner.return_blocks(idx);
            }
        }
    }

    pub(super) fn has_deferred_free(&self) -> bool {
        !self.inner.lock().deferred_free.is_empty()
    }

    /// Reserves new blocks for a registered write. `None` if the blob was deleted.
    pub(crate) fn reserve_blocks(
        &self,
        write_id: u64,
        size_bytes: u64,
        geometry: &DiskGeometry,
    ) -> ExofsResult<Option<PersistedBlobMapping>> {
        let needed = blocks_for(size_bytes, geometry.block_size as u64)?;
        let mut inner = self.inner.lock();
        let idx = inner.active_index(write_id).ok_or(ExofsError::InvalidState)?;
        if inner.active_writes[idx].cancelled {
            return Ok(None);
        }
        let first_block = data_lba_start(geometry.heap_end);
        let mut mapping = PersistedBlobMapping {
            base_lba: first_block,
            allocated_blocks: needed,
            size_bytes,
            block_size: geometry.block_size,
            checksum: 0,
        };
        if needed == 0 {
            return Ok(Some(mapping));
        }
        inner.reserve_free_slots(1)?;
        mapping.base_lba = match inner.take_free_extent(needed, geometry.heap_end) {
            Some(base) => base,
            None => {
                let base = inner.next_lba.max(first_block);
                let end = base.checked_add(needed).ok_or(ExofsError::OffsetOverflow)?;
                if end > geometry.heap_end {
                    return Err(ExofsError::NoSpace);
                }
                inner.next_lba = end;
                base
            }
        };
        inner.active_writes[idx].extent = FreeExtent {
            base_lba: mapping.base_lba,
            blocks: needed,
        };
        Ok(Some(mapping))
    }

    /// True if this group, once its blocks are reserved, leaves enough space for what the
    /// system itself has to write (lists of names, record of each save), or if it does
    /// not use more space than before.
    pub(super) fn leaves_system_reserve(
        &self,
        writes: &[BlobWrite<'_>],
        deletes: &[BlobId],
        geometry: &DiskGeometry,
    ) -> bool {
        let inner = self.inner.lock();
        let unused = inner.unused_blocks(geometry.heap_end);
        let taken: u64 = writes
            .iter()
            .filter_map(|w| inner.active_index(w.write_id))
            .map(|idx| inner.active_writes[idx].extent.blocks)
            .sum();
        // Blocks of the previous versions, free again once this group is saved.
        let given_back: u64 = writes
            .iter()
            .map(|w| &w.blob_id)
            .chain(deletes)
            .filter_map(|blob| inner.map.get(blob))
            .map(|old| old.allocated_blocks)
            .sum();
        given_back >= taken || unused.saturating_add(given_back) >= system_reserve(geometry.heap_end)
    }

    /// Makes a group of finished writes and deletions visible in one single step.
    ///
    /// `writes` are `(write id, content version, mapping)`. On error nothing changed and
    /// the writes keep their blocks. A blob must not be both written and deleted.
    pub(crate) fn publish_writes(
        &self,
        writes: &[(u64, u64, PersistedBlobMapping)],
        deletes: &[BlobId],
        geometry: &DiskGeometry,
    ) -> ExofsResult<Vec<PublishOutcome>> {
        let mut outcomes = Vec::new();
        outcomes
            .try_reserve_exact(writes.len())
            .map_err(|_| ExofsError::NoMemory)?;
        let mut inner = self.inner.lock();
        for &(write_id, _, _) in writes {
            inner.active_index(write_id).ok_or(ExofsError::InvalidState)?;
        }
        inner.reserve_detach(writes.len().saturating_add(deletes.len()))?;
        if !writes.is_empty() {
            inner.check_catalog_room(writes, deletes, geometry)?;
        }

        // Nothing below can fail.
        let heap_end = Some(geometry.heap_end);
        for blob_id in deletes {
            inner.remove_blob(blob_id, heap_end);
        }
        for &(write_id, version, mapping) in writes {
            let Some(idx) = inner.active_index(write_id) else {
                continue;
            };
            let ActiveWrite { blob_id, cancelled, .. } = inner.active_writes[idx];
            let newer = inner.versions.get(&blob_id).is_some_and(|&v| v > version);
            if cancelled || newer {
                inner.return_blocks(idx);
                outcomes.push(if cancelled {
                    PublishOutcome::Cancelled
                } else {
                    PublishOutcome::Superseded
                });
                continue;
            }
            inner.active_writes[idx].extent.blocks = 0;
            if let Some(old) = inner.map.insert(blob_id, mapping) {
                inner.detach(old, heap_end);
            }
            inner.versions.insert(blob_id, version);
            outcomes.push(PublishOutcome::Published);
        }
        Ok(outcomes)
    }

    pub fn free_lba(&self, blob_id: &BlobId) -> ExofsResult<Option<PersistedBlobMapping>> {
        let heap_end = current_disk_heap_end_lba();
        let mut inner = self.inner.lock();
        inner.reserve_detach(1)?;
        Ok(inner.remove_blob(blob_id, heap_end))
    }

    pub(super) fn release_deferred(&self, durable_gen: u64) {
        let mut inner = self.inner.lock();
        let mut i = 0usize;
        while i < inner.deferred_free.len() {
            let entry = inner.deferred_free[i];
            let gen_ready = match entry.release_gen {
                Some(g) => durable_gen >= g,
                None => false,
            };
            if !gen_ready {
                i = i.wrapping_add(1);
                continue;
            }
            if inner
                .add_free_extent(entry.extent.base_lba, entry.extent.blocks, None)
                .is_ok()
            {
                inner.deferred_free.remove(i);
            } else {
                // Keep entry on NoMemory so it is retried later.
                i = i.wrapping_add(1);
            }
        }
    }

    pub(super) fn snapshot_catalog_and_pending_zeros(
        &self,
        block_size: u32,
        exclude_pending: &[(u64, u64)],
        gen: u64,
    ) -> ExofsResult<(
        Vec<(BlobId, PersistedBlobMapping)>,
        Vec<FreeExtent>,
        u64,
        Vec<(u64, u64)>,
    )> {
        let mut excluded_used = Vec::new();
        excluded_used
            .try_reserve(exclude_pending.len())
            .map_err(|_| ExofsError::NoMemory)?;
        excluded_used.resize(exclude_pending.len(), false);

        let mut inner = self.inner.lock();
        let total_mappings = inner
            .map
            .len()
            .checked_add(inner.pending_zero_ranges.len())
            .ok_or(ExofsError::OffsetOverflow)?;
        let mut mappings = Vec::new();
        mappings
            .try_reserve(total_mappings)
            .map_err(|_| ExofsError::NoMemory)?;

        let mut reserved_new_count = 0usize;
        let mut w = 0usize;
        while w < inner.active_writes.len() {
            let aw = inner.active_writes[w];
            if aw.extent.blocks > 0 {
                reserved_new_count = reserved_new_count.saturating_add(1);
            }
            w = w.wrapping_add(1);
        }
        let total_free = inner
            .free_extents
            .len()
            .checked_add(inner.deferred_free.len())
            .and_then(|v| v.checked_add(reserved_new_count))
            .ok_or(ExofsError::OffsetOverflow)?;
        let mut free_extents = Vec::new();
        free_extents
            .try_reserve(total_free)
            .map_err(|_| ExofsError::NoMemory)?;
        let mut pending_zeros = Vec::new();
        pending_zeros
            .try_reserve(inner.pending_zero_ranges.len())
            .map_err(|_| ExofsError::NoMemory)?;

        // Stamp un-snapshotted deferred_free entries with this snapshot's generation
        // in the same critical section as copying the table.
        let mut d = 0usize;
        while d < inner.deferred_free.len() {
            if inner.deferred_free[d].release_gen.is_none() {
                inner.deferred_free[d].release_gen = Some(gen);
            }
            d = d.wrapping_add(1);
        }

        for (blob_id, mapping) in inner.map.iter() {
            mappings.push((*blob_id, *mapping));
        }

        let mut i = 0usize;
        while i < inner.free_extents.len() {
            free_extents.push(inner.free_extents[i]);
            i = i.wrapping_add(1);
        }
        let mut df = 0usize;
        while df < inner.deferred_free.len() {
            free_extents.push(inner.deferred_free[df].extent);
            df = df.wrapping_add(1);
        }
        let mut aw_i = 0usize;
        while aw_i < inner.active_writes.len() {
            let aw = inner.active_writes[aw_i];
            if aw.extent.blocks > 0 {
                free_extents.push(aw.extent);
            }
            aw_i = aw_i.wrapping_add(1);
        }
        merge_free_extents_vec(&mut free_extents);

        let mut k = 0usize;
        while k < inner.pending_zero_ranges.len() {
            let range = inner.pending_zero_ranges[k];
            let mut skipped = false;
            let mut e = 0usize;
            while e < exclude_pending.len() {
                if !excluded_used[e] && exclude_pending[e] == range {
                    excluded_used[e] = true;
                    skipped = true;
                    break;
                }
                e = e.wrapping_add(1);
            }
            if !skipped {
                let (base, count) = range;
                pending_zeros.push((base, count));
                mappings.push((
                    zero_pending_marker_for_lba(base),
                    PersistedBlobMapping {
                        base_lba: base,
                        allocated_blocks: count,
                        size_bytes: 0,
                        block_size,
                        checksum: 0,
                    },
                ));
            }
            k = k.wrapping_add(1);
        }
        Ok((mappings, free_extents, inner.next_lba, pending_zeros))
    }

    pub(super) fn clear_pending_zero_ranges(&self, ranges: &[(u64, u64)]) {
        if ranges.is_empty() {
            return;
        }
        let mut inner = self.inner.lock();
        let mut i = 0usize;
        while i < ranges.len() {
            let target = ranges[i];
            if let Some(pos) = inner.pending_zero_ranges.iter().position(|r| *r == target) {
                inner.pending_zero_ranges.remove(pos);
            }
            i = i.wrapping_add(1);
        }
    }

    pub(super) fn replace_catalog(
        &self,
        mappings: Vec<(BlobId, PersistedBlobMapping)>,
        free_extents: Vec<FreeExtent>,
        next_lba: u64,
        heap_end: Option<u64>,
    ) -> ExofsResult<()> {
        // Build the new state off-lock so an allocation failure leaves the
        // existing in-memory catalog intact.
        let mut local = ObjectStoreInner::new();
        let mut computed_next = next_lba;
        let mut i = 0usize;
        while i < mappings.len() {
            let (blob_id, mapping) = mappings[i];
            computed_next =
                computed_next.max(mapping.base_lba.saturating_add(mapping.allocated_blocks));
            local.map.insert(blob_id, mapping);
            i = i.wrapping_add(1);
        }
        if let Some(end) = heap_end {
            computed_next = computed_next.min(end);
        }
        let mut j = 0usize;
        while j < free_extents.len() {
            let ext = free_extents[j];
            local.add_free_extent(ext.base_lba, ext.blocks, heap_end)?;
            j = j.wrapping_add(1);
        }
        local.next_lba = computed_next;

        let mut inner = self.inner.lock();
        inner.map = local.map;
        inner.free_extents = local.free_extents;
        inner.next_lba = local.next_lba;
        inner.pending_zero_ranges.clear();
        inner.deferred_free.clear();
        inner.active_writes.clear();
        inner.versions.clear();
        Ok(())
    }

    #[cfg(test)]
    pub fn reset_all(&self) {
        let mut persist = PERSIST_LOCK.lock();
        let mut inner = self.inner.lock();
        inner.reset();
        persist.reset();
        super::super::blob_names::reset_requested_removals();
        CATALOG_LOADED.store(false, Ordering::Release);
        CATALOG_LOAD_FAILED.store(false, Ordering::Release);
    }

    #[cfg(test)]
    pub(crate) fn test_accounting_snapshot(&self) -> StoreAccountingSnapshot {
        let inner = self.inner.lock();
        StoreAccountingSnapshot {
            mappings: inner.map.iter().map(|(&k, &v)| (k, v)).collect(),
            free_extents: inner
                .free_extents
                .iter()
                .map(|e| (e.base_lba, e.blocks))
                .collect(),
            deferred_free: inner
                .deferred_free
                .iter()
                .map(|d| (d.extent.base_lba, d.extent.blocks, d.release_gen))
                .collect(),
            active_writes: inner
                .active_writes
                .iter()
                .map(|w| {
                    (
                        w.id,
                        w.blob_id,
                        w.extent.base_lba,
                        w.extent.blocks,
                        w.cancelled,
                    )
                })
                .collect(),
            next_lba: inner.next_lba,
        }
    }
}

#[cfg(test)]
pub(crate) struct StoreAccountingSnapshot {
    pub mappings: Vec<(BlobId, PersistedBlobMapping)>,
    pub free_extents: Vec<(u64, u64)>,
    pub deferred_free: Vec<(u64, u64, Option<u64>)>,
    /// (id, blob, first block, blocks, cancelled)
    pub active_writes: Vec<(u64, BlobId, u64, u64, bool)>,
    pub next_lba: u64,
}
