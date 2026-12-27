//! Writes contents: room first, then the blocks, then the catalog.

use alloc::vec::Vec;

use crate::fs::exofs::cache::blob_cache::{next_content_version, BlobSnapshot};
use crate::fs::exofs::core::{BlobId, DiskOffset, ExofsError, ExofsResult};
use crate::fs::exofs::storage::virtio_adapter;

#[cfg(test)]
use crate::fs::exofs::test_support::TestUnwrapExt;
use super::extents::{ContentSum, PersistedBlobMapping, PublishOutcome};
use super::load::ensure_catalog_loaded;
use super::persist::{
    maybe_yield_io, persist_catalog_to_global_disk, persist_catalog_to_global_disk_with_sync,
};
use super::store::OBJECT_STORE;
use super::zones::{DiskGeometry, disk_geometry};

/// Content of a blob, read block by block.
pub(crate) trait BlobData {
    fn size(&self) -> usize;
    /// Copies the content at `offset`; bytes past the end are zero.
    fn read_into(&self, offset: usize, out: &mut [u8]);
}

impl BlobData for &[u8] {
    fn size(&self) -> usize {
        self.len()
    }

    fn read_into(&self, offset: usize, out: &mut [u8]) {
        out.fill(0);
        let end = self.len().min(offset.saturating_add(out.len()));
        if offset < end {
            out[..end - offset].copy_from_slice(&self[offset..end]);
        }
    }
}

impl BlobData for BlobSnapshot {
    fn size(&self) -> usize {
        self.len()
    }

    fn read_into(&self, offset: usize, out: &mut [u8]) {
        BlobSnapshot::read_into(self, offset, out);
    }
}

/// One blob to save.
pub(crate) struct BlobWrite<'a> {
    /// Registration in a `WriteTickets`.
    pub write_id: u64,
    pub blob_id: BlobId,
    /// Orders two saves of the same blob: an older content never replaces a newer one.
    pub version: u64,
    pub data: &'a dyn BlobData,
}

#[cfg(test)]
pub fn free_blob_mapping(blob_id: &BlobId) -> ExofsResult<Option<PersistedBlobMapping>> {
    ensure_catalog_loaded()?;
    let freed = OBJECT_STORE.free_lba(blob_id)?;
    if freed.is_some() {
        let _ = persist_catalog_to_global_disk()?;
    }
    Ok(freed)
}

/// Registrations of a group of writes. Dropping it gives back every block not
/// published, whatever the reason.
pub(crate) struct WriteTickets {
    pub(super) first: u64,
    pub(super) count: u64,
}

impl WriteTickets {
    /// Must be called before the content of the blobs is read: a deletion that
    /// happens afterwards cancels the write.
    pub(crate) fn register(blobs: &[BlobId]) -> ExofsResult<Self> {
        Ok(Self {
            first: OBJECT_STORE.begin_writes(blobs)?,
            count: blobs.len() as u64,
        })
    }

    /// Write id of the `index`-th blob.
    pub(crate) fn id(&self, index: usize) -> u64 {
        self.first + index as u64
    }
}

impl Drop for WriteTickets {
    fn drop(&mut self) {
        OBJECT_STORE.end_writes(self.first, self.count);
    }
}

/// Reserves blocks for every write, or for none of them.
fn reserve_all(
    writes: &[BlobWrite<'_>],
    geometry: &DiskGeometry,
) -> ExofsResult<Vec<Option<PersistedBlobMapping>>> {
    let mut out = Vec::new();
    out.try_reserve_exact(writes.len())
        .map_err(|_| ExofsError::NoMemory)?;
    out.resize(writes.len(), None);
    // The largest first: what `could_save` has told programs depends on it.
    let mut order = Vec::new();
    order.try_reserve_exact(writes.len()).map_err(|_| ExofsError::NoMemory)?;
    order.extend(0..writes.len());
    order.sort_unstable_by_key(|&i: &usize| core::cmp::Reverse(writes[i].data.size()));
    for i in order {
        let write = &writes[i];
        match OBJECT_STORE.reserve_blocks(write.write_id, write.data.size() as u64, geometry) {
            Ok(mapping) => out[i] = mapping,
            Err(e) => {
                OBJECT_STORE.release_reservations(writes.iter().map(|w| w.write_id));
                return Err(e);
            }
        }
    }
    Ok(out)
}

/// Same as `reserve_all`, after making the blocks of the previous versions usable
/// if they are only waiting for a durable catalog.
fn reserve_or_reclaim(
    writes: &[BlobWrite<'_>],
    geometry: &DiskGeometry,
) -> ExofsResult<Vec<Option<PersistedBlobMapping>>> {
    match reserve_all(writes, geometry) {
        Err(ExofsError::NoSpace) if OBJECT_STORE.has_deferred_free() => {
            let _ = persist_catalog_to_global_disk()?;
            reserve_all(writes, geometry)
        }
        result => result,
    }
}

/// Writes the content of one blob into the blocks reserved for it.
/// Writes a content, and returns its checksum.
fn write_blob_blocks(
    write: &BlobWrite<'_>,
    mapping: &PersistedBlobMapping,
    block: &mut [u8],
) -> ExofsResult<u32> {
    virtio_adapter::with_global_disk(|device| {
        if device.block_size() != mapping.block_size {
            return Err(ExofsError::InvalidState);
        }
        let mut sum = ContentSum(0);
        let mut pos = 0usize;
        let mut lba = mapping.base_lba;
        while pos < write.data.size() {
            write.data.read_into(pos, block);
            sum.add(&block[..block.len().min(write.data.size() - pos)]);
            device.write_block(lba, block)?;
            lba = lba.saturating_add(1);
            pos = pos.saturating_add(block.len());
            maybe_yield_io();
        }
        Ok(sum.value())
    })
}

/// Saves a group of blobs and removes others, all in one step: after a power cut the
/// disk holds the whole change or none of it.
///
/// Every blob goes to new blocks. The blobs must be registered in a `WriteTickets`,
/// and none of them may be in `deletes`. On error, nothing of the group is published
/// and the registrations remain valid for another attempt, except if the error comes
/// from the final catalog write: the group is then published in RAM only.
///
/// `files` tells that the group holds the content of files: it is then refused
/// (`NoSpace`) if it would take the last blocks, see `leaves_system_reserve`.
pub(crate) fn save_blobs(
    writes: &[BlobWrite<'_>],
    deletes: &[BlobId],
    files: bool,
    sync: bool,
) -> ExofsResult<Vec<PublishOutcome>> {
    let outcomes = save_blobs_in_ram(writes, deletes, files)?;
    let _ = persist_catalog_to_global_disk_with_sync(sync)?;
    Ok(outcomes)
}

/// First part of `save_blobs`: everything but the catalog.
fn save_blobs_in_ram(
    writes: &[BlobWrite<'_>],
    deletes: &[BlobId],
    files: bool,
) -> ExofsResult<Vec<PublishOutcome>> {
    ensure_catalog_loaded()?;
    let geometry = disk_geometry()?;
    let mappings = reserve_or_reclaim(writes, &geometry)?;

    let result = if files && !OBJECT_STORE.leaves_system_reserve(writes, deletes, &geometry) {
        Err(ExofsError::NoSpace)
    } else {
        write_and_publish(writes, &mappings, deletes, &geometry)
    };
    if result.is_err() {
        OBJECT_STORE.release_reservations(writes.iter().map(|w| w.write_id));
    }
    result
}

fn write_and_publish(
    writes: &[BlobWrite<'_>],
    mappings: &[Option<PersistedBlobMapping>],
    deletes: &[BlobId],
    geometry: &DiskGeometry,
) -> ExofsResult<Vec<PublishOutcome>> {
    let mut block = Vec::new();
    block
        .try_reserve_exact(geometry.block_size as usize)
        .map_err(|_| ExofsError::NoMemory)?;
    block.resize(geometry.block_size as usize, 0);
    let mut ready = Vec::new();
    ready
        .try_reserve_exact(writes.len())
        .map_err(|_| ExofsError::NoMemory)?;
    for (write, mapping) in writes.iter().zip(mappings) {
        // Deleted before its blocks were reserved: published as cancelled.
        let mut mapping = mapping.unwrap_or(PersistedBlobMapping {
            base_lba: 0,
            allocated_blocks: 0,
            size_bytes: 0,
            block_size: geometry.block_size,
            checksum: 0,
        });
        if mapping.allocated_blocks > 0 {
            mapping.checksum = write_blob_blocks(write, &mapping, &mut block)?;
        }
        ready.push((write.write_id, write.version, mapping));
    }
    OBJECT_STORE.publish_writes(&ready, deletes, geometry)
}

pub fn persist_blob_data_if_disk(blob_id: BlobId, data: &[u8], sync: bool) -> ExofsResult<bool> {
    persist_blob_data_if_disk_options(blob_id, data, sync, true)
}

/// Saves one blob whose content does not come from the blob cache.
///
/// Returns `false` if there is no disk, or if the blob was deleted or replaced by a newer
/// content during the write.
pub(crate) fn persist_blob_data_if_disk_options(
    blob_id: BlobId,
    data: &[u8],
    sync: bool,
    update_catalog: bool,
) -> ExofsResult<bool> {
    if !virtio_adapter::has_global_disk() {
        return Ok(false);
    }
    let tickets = WriteTickets::register(&[blob_id])?;
    let write = BlobWrite {
        write_id: tickets.id(0),
        blob_id,
        version: next_content_version(),
        data: &data,
    };
    let outcomes = save_blobs_in_ram(&[write], &[], false)?;
    if update_catalog {
        let _ = persist_catalog_to_global_disk_with_sync(sync)?;
    } else if sync {
        virtio_adapter::flush_global_disk().map_err(|_| ExofsError::NvmeFlushFailed)?;
    }
    Ok(outcomes.first() == Some(&PublishOutcome::Published))
}

/// Saves a blob whose content depends on its own position on disk: `build` receives
/// the offset of its first byte and returns exactly `size` bytes.
pub(crate) fn persist_positioned_blob(
    blob_id: BlobId,
    size: usize,
    sync: bool,
    build: impl FnOnce(DiskOffset) -> ExofsResult<Vec<u8>>,
) -> ExofsResult<Vec<u8>> {
    ensure_catalog_loaded()?;
    let geometry = disk_geometry()?;
    let tickets = WriteTickets::register(&[blob_id])?;
    let placeholder = SizeOnly(size);
    let reservation = BlobWrite {
        write_id: tickets.id(0),
        blob_id,
        version: next_content_version(),
        data: &placeholder,
    };
    let mapping = reserve_or_reclaim(core::slice::from_ref(&reservation), &geometry)?
        .first()
        .copied()
        .flatten()
        .ok_or(ExofsError::InvalidState)?;
    let content = build(DiskOffset(
        mapping
            .base_lba
            .checked_mul(geometry.block_size as u64)
            .ok_or(ExofsError::OffsetOverflow)?,
    ))?;
    if content.len() != size {
        return Err(ExofsError::InvalidSize);
    }
    let bytes = content.as_slice();
    let write = BlobWrite {
        data: &bytes,
        ..reservation
    };
    let _ = write_and_publish(&[write], &[Some(mapping)], &[], &geometry)?;
    let _ = persist_catalog_to_global_disk_with_sync(sync)?;
    Ok(content)
}

/// Stands for a content whose size is known before the content itself.
pub(super) struct SizeOnly(pub(super) usize);

impl BlobData for SizeOnly {
    fn size(&self) -> usize {
        self.0
    }

    fn read_into(&self, _offset: usize, out: &mut [u8]) {
        out.fill(0);
    }
}
