//! Which blocks are free, taken, or about to be written: the state behind the lock.

use alloc::collections::BTreeMap;
use alloc::vec::Vec;

use crate::fs::exofs::core::{BlobId, ExofsError, ExofsResult};
use crate::fs::exofs::core::blob_id::crc32c::crc32c_update;

#[cfg(test)]
use crate::fs::exofs::test_support::TestUnwrapExt;
use super::format::{
    OBJECT_INDEX_ENTRY_SIZE, OBJECT_INDEX_FREE_ENTRY_SIZE, OBJECT_INDEX_HEADER_SIZE_V2,
};
use super::zones::{DiskGeometry, clamp_extent, data_lba_start};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PersistedBlobMapping {
    pub base_lba: u64,
    pub allocated_blocks: u64,
    pub size_bytes: u64,
    pub block_size: u32,
    /// CRC32C of the content, never 0. 0: written by an older system, not checked.
    pub checksum: u32,
}

/// Checksum of a content, computed block after block from `ContentSum(0)`.
pub(super) struct ContentSum(pub(super) u32);

impl ContentSum {
    pub(super) fn add(&mut self, bytes: &[u8]) {
        self.0 = crc32c_update(self.0, bytes);
    }

    pub(super) fn value(self) -> u32 {
        // 0 means "unknown" on the disk.
        if self.0 == 0 { u32::MAX } else { self.0 }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in super::super) struct FreeExtent {
    pub(in super::super) base_lba: u64,
    pub(in super::super) blocks: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct DeferredFreeEntry {
    pub(super) extent: FreeExtent,
    pub(super) release_gen: Option<u64>,
}

/// A write in progress. Registered before its content is read, so that a deletion
/// happening at any later point is seen (`cancelled`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct ActiveWrite {
    pub(super) id: u64,
    pub(super) blob_id: BlobId,
    /// Blocks reserved for this write (`blocks == 0`: none).
    pub(super) extent: FreeExtent,
    pub(super) cancelled: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PublishOutcome {
    Published,
    /// The blob was deleted during the write: nothing kept.
    Cancelled,
    /// A newer version of the blob was published during the write: nothing kept.
    Superseded,
}

pub(super) fn merge_free_extents_vec(list: &mut Vec<FreeExtent>) {
    // Unstable: a stable sort would allocate.
    list.sort_unstable_by_key(|extent| extent.base_lba);
    let mut write = 0usize;
    let mut read = 0usize;
    while read < list.len() {
        let mut cur = list[read];
        read = read.wrapping_add(1);
        while read < list.len() {
            let next = list[read];
            let cur_end = cur.base_lba.saturating_add(cur.blocks);
            if cur_end < next.base_lba {
                break;
            }
            let next_end = next.base_lba.saturating_add(next.blocks);
            cur.blocks = next_end.saturating_sub(cur.base_lba);
            read = read.wrapping_add(1);
        }
        list[write] = cur;
        write = write.wrapping_add(1);
    }
    list.truncate(write);
}

pub(super) struct ObjectStoreInner {
    pub(super) map: BTreeMap<BlobId, PersistedBlobMapping>,
    pub(super) free_extents: Vec<FreeExtent>,
    pub(super) next_lba: u64,
    pub(super) pending_zero_ranges: Vec<(u64, u64)>,
    pub(super) deferred_free: Vec<DeferredFreeEntry>,
    /// Sorted by `id`.
    pub(super) active_writes: Vec<ActiveWrite>,
    /// Content version of each blob published since the mount (RAM only).
    pub(super) versions: BTreeMap<BlobId, u64>,
}

impl ObjectStoreInner {
    pub(super) const fn new() -> Self {
        Self {
            map: BTreeMap::new(),
            free_extents: Vec::new(),
            next_lba: 0,
            pending_zero_ranges: Vec::new(),
            deferred_free: Vec::new(),
            active_writes: Vec::new(),
            versions: BTreeMap::new(),
        }
    }

    #[cfg(test)]
    pub(super) fn reset(&mut self) {
        self.map.clear();
        self.free_extents.clear();
        self.next_lba = 0;
        self.pending_zero_ranges.clear();
        self.deferred_free.clear();
        self.active_writes.clear();
        self.versions.clear();
    }

    pub(super) fn add_free_extent(
        &mut self,
        base_lba: u64,
        blocks: u64,
        heap_end: Option<u64>,
    ) -> ExofsResult<()> {
        let Some(ext) = clamp_extent(base_lba, blocks, heap_end) else {
            return Ok(());
        };
        self.reserve_free_slots(1)?;
        self.free_extents.push(ext);
        merge_free_extents_vec(&mut self.free_extents);
        Ok(())
    }

    /// Makes room for `extra` free extents, on top of one per write holding blocks:
    /// giving back the blocks of a write never needs memory.
    pub(super) fn reserve_free_slots(&mut self, extra: usize) -> ExofsResult<()> {
        let holding = self.active_writes.iter().filter(|w| w.extent.blocks > 0).count();
        self.free_extents
            .try_reserve(holding.saturating_add(extra))
            .map_err(|_| ExofsError::NoMemory)
    }

    pub(super) fn active_index(&self, write_id: u64) -> Option<usize> {
        self.active_writes.binary_search_by_key(&write_id, |w| w.id).ok()
    }

    /// Gives back the blocks reserved by a write (slot kept by `reserve_free_slots`).
    pub(super) fn return_blocks(&mut self, idx: usize) {
        let extent = self.active_writes[idx].extent;
        self.active_writes[idx].extent.blocks = 0;
        if extent.blocks > 0 {
            self.free_extents.push(extent);
            merge_free_extents_vec(&mut self.free_extents);
        }
    }

    /// Makes room for `count` calls to `detach`.
    pub(super) fn reserve_detach(&mut self, count: usize) -> ExofsResult<()> {
        self.deferred_free
            .try_reserve(count)
            .map_err(|_| ExofsError::NoMemory)?;
        self.pending_zero_ranges
            .try_reserve(count)
            .map_err(|_| ExofsError::NoMemory)
    }

    /// Retires the blocks of a mapping that leaves the table. They stay unusable
    /// until a catalog that no longer references them is durable.
    pub(super) fn detach(&mut self, mapping: PersistedBlobMapping, heap_end: Option<u64>) {
        let end = mapping.base_lba.saturating_add(mapping.allocated_blocks);
        if let Some(limit) = heap_end {
            // Part lying in the reserved zone at the end of the disk: to be zeroed.
            let start = mapping.base_lba.max(limit);
            if start < end {
                self.pending_zero_ranges.push((start, end - start));
            }
        }
        if let Some(extent) = clamp_extent(mapping.base_lba, mapping.allocated_blocks, heap_end) {
            self.deferred_free.push(DeferredFreeEntry {
                extent,
                release_gen: None,
            });
        }
    }

    /// Removes a blob from the table and cancels its writes in progress.
    pub(super) fn remove_blob(&mut self, blob_id: &BlobId, heap_end: Option<u64>) -> Option<PersistedBlobMapping> {
        for write in self.active_writes.iter_mut().filter(|w| w.blob_id == *blob_id) {
            write.cancelled = true;
        }
        self.versions.remove(blob_id);
        let mapping = self.map.remove(blob_id)?;
        self.detach(mapping, heap_end);
        Some(mapping)
    }

    /// Checks that the catalog still fits on disk once this group is published.
    ///
    /// Without this check the group would be visible in RAM but could never be saved,
    /// and neither could anything after it.
    pub(super) fn check_catalog_room(
        &self,
        writes: &[(u64, u64, PersistedBlobMapping)],
        deletes: &[BlobId],
        geometry: &DiskGeometry,
    ) -> ExofsResult<()> {
        let mut entries = self.map.len().saturating_add(self.pending_zero_ranges.len());
        // Upper bound: neighbouring extents are merged when the catalog is written.
        let holding = self.active_writes.iter().filter(|w| w.extent.blocks > 0).count();
        let extents = self.free_extents.len() + self.deferred_free.len() + holding + deletes.len();
        let mut leaving = |mapping: &PersistedBlobMapping| {
            // Blocks of the reserved zone leave one entry behind until they are zeroed.
            if mapping.base_lba.saturating_add(mapping.allocated_blocks) > geometry.heap_end {
                entries = entries.saturating_add(1);
            }
        };
        let mut added = 0usize;
        for &(write_id, _, _) in writes {
            let Some(write) = self.active_index(write_id).map(|i| &self.active_writes[i]) else {
                continue;
            };
            match self.map.get(&write.blob_id) {
                _ if write.cancelled => {}
                Some(old) => leaving(old),
                None => added += 1,
            }
        }
        let mut removed = 0usize;
        for old in deletes.iter().filter_map(|b| self.map.get(b)) {
            leaving(old);
            removed += 1;
        }
        let entries = entries.saturating_add(added).saturating_sub(removed);
        let needed = OBJECT_INDEX_HEADER_SIZE_V2 as u64
            + entries as u64 * OBJECT_INDEX_ENTRY_SIZE as u64
            + extents as u64 * OBJECT_INDEX_FREE_ENTRY_SIZE as u64;
        if needed > geometry.catalog_bytes {
            return Err(ExofsError::NoSpace);
        }
        Ok(())
    }

    /// Without a content, or waiting for a durable catalog to be free again.
    pub(super) fn unused_blocks(&self, heap_end: u64) -> u64 {
        let waiting = self.deferred_free.iter().map(|d| d.extent.blocks);
        self.free_extents.iter().map(|e| e.blocks).chain(waiting).sum::<u64>() + self.tail(heap_end)
    }

    /// Free blocks after the last content.
    pub(super) fn tail(&self, heap_end: u64) -> u64 {
        heap_end.saturating_sub(self.next_lba.max(data_lba_start(heap_end)))
    }

    /// Takes the smallest free extent where `needed_blocks` fit, so that large ones stay whole.
    pub(super) fn take_free_extent(&mut self, needed_blocks: u64, heap_end: u64) -> Option<u64> {
        let usable = |extent: &FreeExtent| {
            extent.blocks >= needed_blocks
                && extent.base_lba.checked_add(needed_blocks).is_some_and(|end| end <= heap_end)
        };
        let extents = self.free_extents.iter().enumerate().filter(|(_, extent)| usable(extent));
        let (at, _) = extents.min_by_key(|(_, extent)| extent.blocks)?;
        let extent = &mut self.free_extents[at];
        let base = extent.base_lba;
        extent.base_lba += needed_blocks;
        extent.blocks -= needed_blocks;
        if extent.blocks == 0 {
            self.free_extents.remove(at);
        }
        Some(base)
    }
}

/// True if each of `sizes`, in blocks, finds a place in one piece: the largest first, each in the smallest of
/// `holes` where it fits, or in the `tail` of the disk. [`reserve_all`] does the same.
pub(super) fn all_find_a_place(sizes: &mut [u64], holes: &mut Vec<u64>, mut tail: u64) -> bool {
    holes.sort_unstable();
    sizes.sort_unstable_by_key(|&size| core::cmp::Reverse(size));
    sizes.iter().take_while(|&&size| size > 0).all(|&size| {
        let at = holes.partition_point(|&hole| hole < size);
        if at == holes.len() {
            let fits = size <= tail;
            tail = tail.saturating_sub(size);
            return fits;
        }
        let left = holes.remove(at) - size;
        if left > 0 {
            // One was just removed: there is room.
            holes.insert(holes.partition_point(|&hole| hole < left), left);
        }
        true
    })
}
