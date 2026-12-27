//! Reads contents, and says when one is not what was written.

use alloc::vec::Vec;

use crate::fs::exofs::cache::blob_cache::{contiguous_buffer, BlobPageWriter};
use crate::fs::exofs::core::{BlobId, ExofsError, ExofsResult};
use crate::fs::exofs::storage::virtio_adapter;

#[cfg(test)]
use crate::fs::exofs::test_support::TestUnwrapExt;
use super::extents::{ContentSum, PersistedBlobMapping};
use super::load::ensure_catalog_loaded;
use super::persist::maybe_yield_io;
use super::store::OBJECT_STORE;

pub fn persisted_size(blob_id: &BlobId) -> ExofsResult<Option<u64>> {
    ensure_catalog_loaded()?;
    Ok(OBJECT_STORE.persisted_size(blob_id))
}

/// Where a blob is on the disk and which version it is: changes with every save.
pub(crate) fn stored_state(blob_id: &BlobId) -> Option<(PersistedBlobMapping, Option<u64>)> {
    let inner = OBJECT_STORE.inner.lock();
    let mapping = inner.map.get(blob_id).copied()?;
    Some((mapping, inner.versions.get(blob_id).copied()))
}

pub fn lookup_mapping(blob_id: &BlobId) -> ExofsResult<Option<PersistedBlobMapping>> {
    ensure_catalog_loaded()?;
    Ok(OBJECT_STORE.lookup(blob_id))
}

pub fn mapping_disk_offset(
    blob_id: &BlobId,
) -> ExofsResult<Option<crate::fs::exofs::core::DiskOffset>> {
    Ok(lookup_mapping(blob_id)?.map(|mapping| {
        crate::fs::exofs::core::DiskOffset(
            mapping.base_lba.saturating_mul(mapping.block_size as u64),
        )
    }))
}

pub fn load_blob_data_if_available(blob_id: &BlobId) -> ExofsResult<Option<Vec<u8>>> {
    read_stable(blob_id, |mapping| {
        let mut out = contiguous_buffer(mapping.size_bytes as usize)?;
        let found = read_mapped_blob(mapping, |bytes| {
            out.extend_from_slice(bytes);
            Ok(())
        })?;
        Ok(found.then_some(out))
    })
}

/// Same as [`load_blob_data_if_available`], in cache pages: the only way to read a file
/// larger than the biggest allocation. Calls `pause` between two blocks.
pub(crate) fn load_blob_pages_if_available(blob_id: &BlobId, pause: &dyn Fn()) -> ExofsResult<Option<BlobPageWriter>> {
    read_stable(blob_id, |mapping| {
        let mut out = BlobPageWriter::new(mapping.size_bytes as usize)?;
        let found = read_mapped_blob(mapping, |bytes| {
            pause();
            out.push(bytes)
        })?;
        Ok(found.then_some(out))
    })
}

/// Reads a whole content for its checksum only. `Ok(false)` if the disk does not have it.
pub(crate) fn verify_blob(blob_id: &BlobId) -> ExofsResult<bool> {
    read_stable(blob_id, |mapping| Ok(read_mapped_blob(mapping, |_| Ok(()))?.then_some(()))).map(|found| found.is_some())
}

/// What can be read of a content, good or not: at least its start. For repairs only.
pub(crate) fn load_damaged(blob_id: &BlobId) -> ExofsResult<Vec<u8>> {
    ensure_catalog_loaded()?;
    let Some((mapping, _)) = stored_state(blob_id) else { return Ok(Vec::new()) };
    let mut out = contiguous_buffer(mapping.size_bytes as usize)?;
    match read_mapped_blob(mapping, |bytes| {
        out.extend_from_slice(bytes);
        Ok(())
    }) {
        Err(ExofsError::NoMemory) => Err(ExofsError::NoMemory),
        _ => Ok(out),
    }
}

/// Every content that the disk has, with its size.
pub(crate) fn stored_contents() -> ExofsResult<Vec<(BlobId, u64)>> {
    ensure_catalog_loaded()?;
    let inner = OBJECT_STORE.inner.lock();
    let mut out = Vec::new();
    out.try_reserve_exact(inner.map.len()).map_err(|_| ExofsError::NoMemory)?;
    out.extend(inner.map.iter().map(|(blob, mapping)| (*blob, mapping.size_bytes)));
    Ok(out)
}

/// Runs `read` on the place of a blob on the disk, again if the blob moved meanwhile.
fn read_stable<T>(
    blob_id: &BlobId,
    read: impl Fn(PersistedBlobMapping) -> ExofsResult<Option<T>>,
) -> ExofsResult<Option<T>> {
    ensure_catalog_loaded()?;
    // Every save moves the blob. If it moved while it was being read, its former
    // blocks may already hold something else: read it again.
    let mut attempts = 0u32;
    loop {
        let state = stored_state(blob_id);
        let Some((mapping, _)) = state else {
            return Ok(None);
        };
        let data = read(mapping);
        // The version too: after several saves a blob may be back at the same place.
        if stored_state(blob_id) == state {
            return data;
        }
        attempts = attempts.wrapping_add(1);
        if attempts >= 16 {
            return Err(ExofsError::IoError);
        }
    }
}

/// Gives the content of a blob to `sink`, block after block. `false` without a disk. The content
/// is only good if there is no error: its checksum is known at the end.
fn read_mapped_blob(
    mapping: PersistedBlobMapping,
    sink: impl FnMut(&[u8]) -> ExofsResult<()>,
) -> ExofsResult<bool> {
    if mapping.size_bytes == 0 {
        return Ok(true);
    }
    if !virtio_adapter::has_global_disk() {
        return Ok(false);
    }
    virtio_adapter::with_global_disk(|device| read_content(device, mapping, sink)).map(|()| true)
}

/// Same, from a disk that is not used yet.
pub(in super::super) fn read_content(
    device: &dyn crate::fs::exofs::recovery::boot_recovery::BlockDevice,
    mapping: PersistedBlobMapping,
    mut sink: impl FnMut(&[u8]) -> ExofsResult<()>,
) -> ExofsResult<()> {
    if device.block_size() != mapping.block_size {
        return Err(ExofsError::InvalidState);
    }
    let block_size = mapping.block_size as usize;
    let mut remaining = mapping.size_bytes as usize;
    let mut lba = mapping.base_lba;
    let mut sum = ContentSum(0);
    let mut block = contiguous_buffer(block_size)?;
    block.resize(block_size, 0);
    while remaining > 0 {
        device.read_block(lba, &mut block)?;
        let take = core::cmp::min(remaining, block_size);
        sum.add(&block[..take]);
        sink(&block[..take])?;
        lba = lba.saturating_add(1);
        remaining = remaining.saturating_sub(take);
        maybe_yield_io();
    }
    if mapping.size_bytes != 0 && mapping.checksum != 0 && sum.value() != mapping.checksum {
        // Better no content than a wrong one.
        return Err(ExofsError::ChecksumMismatch);
    }
    Ok(())
}
