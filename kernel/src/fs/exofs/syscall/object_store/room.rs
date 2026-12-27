//! How much room is left, and whether a save could fit.

use alloc::vec::Vec;

use crate::fs::exofs::core::{BlobId, ExofsError, ExofsResult};
use crate::fs::exofs::storage::virtio_adapter;

#[cfg(test)]
use crate::fs::exofs::test_support::TestUnwrapExt;
use super::extents::{all_find_a_place, merge_free_extents_vec};
use super::load::ensure_catalog_loaded;
use super::store::OBJECT_STORE;
use super::zones::{LAST_GEOMETRY, data_lba_start, disk_geometry, system_reserve};

/// Blocks of the disk, for one blob that a program is about to change.
pub(crate) struct Room {
    pub block_size: u64,
    pub total: u64,
    /// Without a content, or free again after the next save.
    pub unused: u64,
    /// The largest content that has a place now.
    pub largest: u64,
    /// Not for files.
    pub reserve: u64,
    /// Those of the version of this blob that is on the disk.
    pub given_back: u64,
}

/// `None` without a disk.
pub(crate) fn room_for(blob_id: &BlobId) -> ExofsResult<Option<Room>> {
    if !virtio_adapter::has_global_disk() {
        return Ok(None);
    }
    ensure_catalog_loaded()?;
    if LAST_GEOMETRY.lock().0 == 0 {
        disk_geometry()?;
    }
    let (block_size, heap_end) = *LAST_GEOMETRY.lock();
    let inner = OBJECT_STORE.inner.lock();
    Ok(Some(Room {
        block_size: block_size.into(),
        total: heap_end - data_lba_start(heap_end),
        unused: inner.unused_blocks(heap_end),
        largest: inner.free_extents.iter().map(|extent| extent.blocks).max().unwrap_or(0).max(inner.tail(heap_end)),
        reserve: system_reserve(heap_end),
        given_back: inner.map.get(blob_id).map_or(0, |old| old.allocated_blocks),
    }))
}

/// True if contents of these sizes, in blocks, could all be saved now, each one in one piece.
pub(crate) fn could_save(sizes: &mut [u64]) -> ExofsResult<bool> {
    let (_, heap_end) = *LAST_GEOMETRY.lock();
    let (mut extents, tail) = {
        let inner = OBJECT_STORE.inner.lock();
        let waiting = inner.deferred_free.iter().map(|d| d.extent);
        let mut extents = Vec::new();
        extents
            .try_reserve_exact(inner.free_extents.len() + inner.deferred_free.len())
            .map_err(|_| ExofsError::NoMemory)?;
        extents.extend(inner.free_extents.iter().copied().chain(waiting));
        (extents, inner.tail(heap_end))
    };
    merge_free_extents_vec(&mut extents);
    let mut holes = Vec::new();
    holes.try_reserve_exact(extents.len()).map_err(|_| ExofsError::NoMemory)?;
    holes.extend(extents.iter().map(|extent| extent.blocks));
    Ok(all_find_a_place(sizes, &mut holes, tail))
}
