//! The catalog as bytes: both versions, with their checksums.

use alloc::vec::Vec;

use crate::fs::exofs::cache::blob_cache::contiguous_buffer;
use crate::fs::exofs::core::{BlobId, ExofsError, ExofsResult};

#[cfg(test)]
use crate::fs::exofs::test_support::TestUnwrapExt;
use super::extents::{FreeExtent, PersistedBlobMapping};
use super::zones::{
    CatalogCopyLayout, OBJECT_INDEX_COPY_B_LBA_NORMAL, OBJECT_INDEX_COPY_B_LBA_SMALL,
    OBJECT_INDEX_LBA, ranges_overlap,
};

pub(super) const OBJECT_INDEX_MAGIC: u32 = 0x4558_4F49; // "EXOI"
pub(super) const OBJECT_INDEX_VERSION: u16 = 1;
const OBJECT_INDEX_VERSION_V2: u16 = 2;
const OBJECT_INDEX_HEADER_SIZE: usize = 32;
pub(in super::super) const OBJECT_INDEX_HEADER_SIZE_V2: usize = 72;
pub(in super::super) const OBJECT_INDEX_ENTRY_SIZE: usize = 64;
pub(super) const OBJECT_INDEX_FREE_ENTRY_SIZE: usize = 16;

#[cfg(test)]
pub(crate) fn test_serialize_catalog_v2(
    mappings: &[(BlobId, PersistedBlobMapping)],
    free_extents: &[(u64, u64)],
    next_lba: u64,
    block_size: usize,
    generation: u64,
    max_blocks: u64,
) -> ExofsResult<Vec<u8>> {
    let free: Vec<FreeExtent> = free_extents
        .iter()
        .map(|&(base_lba, blocks)| FreeExtent { base_lba, blocks })
        .collect();
    serialize_catalog_v2(mappings, &free, next_lba, block_size, generation, max_blocks)
}

fn push_u16(buf: &mut Vec<u8>, value: u16) {
    buf.extend_from_slice(&value.to_le_bytes());
}

fn push_u32(buf: &mut Vec<u8>, value: u32) {
    buf.extend_from_slice(&value.to_le_bytes());
}

fn push_u64(buf: &mut Vec<u8>, value: u64) {
    buf.extend_from_slice(&value.to_le_bytes());
}

pub(super) fn read_u16(buf: &[u8], off: usize) -> ExofsResult<u16> {
    if off.saturating_add(2) > buf.len() {
        return Err(ExofsError::CorruptedStructure);
    }
    Ok(u16::from_le_bytes([buf[off], buf[off + 1]]))
}

pub(super) fn read_u32(buf: &[u8], off: usize) -> ExofsResult<u32> {
    if off.saturating_add(4) > buf.len() {
        return Err(ExofsError::CorruptedStructure);
    }
    Ok(u32::from_le_bytes([
        buf[off],
        buf[off + 1],
        buf[off + 2],
        buf[off + 3],
    ]))
}

fn read_u64(buf: &[u8], off: usize) -> ExofsResult<u64> {
    if off.saturating_add(8) > buf.len() {
        return Err(ExofsError::CorruptedStructure);
    }
    Ok(u64::from_le_bytes([
        buf[off],
        buf[off + 1],
        buf[off + 2],
        buf[off + 3],
        buf[off + 4],
        buf[off + 5],
        buf[off + 6],
        buf[off + 7],
    ]))
}

pub(in super::super) struct ParsedCatalog {
    pub(in super::super) mappings: Vec<(BlobId, PersistedBlobMapping)>,
    pub(in super::super) free_extents: Vec<FreeExtent>,
    pub(in super::super) next_lba: u64,
    pub(in super::super) generation: u64,
    pub(in super::super) raw_len: u64,
}

pub(super) enum CopyStatus {
    AllZero,
    ValidV2(ParsedCatalog),
    ValidV1(ParsedCatalog),
    UnknownVersion,
    Damaged(ExofsError),
}

fn compute_v2_checksum(buf: &[u8], payload_len: usize) -> [u8; 32] {
    let mut hasher = blake3::Hasher::new();
    hasher.update(&buf[0..40]);
    hasher.update(&buf[OBJECT_INDEX_HEADER_SIZE_V2..payload_len]);
    *hasher.finalize().as_bytes()
}

fn ct_eq_32(a: &[u8], b: &[u8; 32]) -> bool {
    if a.len() != 32 {
        return false;
    }
    let mut diff = 0u8;
    let mut i = 0usize;
    while i < 32 {
        diff |= a[i] ^ b[i];
        i = i.wrapping_add(1);
    }
    diff == 0
}

pub(super) fn serialize_catalog_v2(
    mappings: &[(BlobId, PersistedBlobMapping)],
    free_extents: &[FreeExtent],
    next_lba: u64,
    block_size: usize,
    generation: u64,
    max_blocks: u64,
) -> ExofsResult<Vec<u8>> {
    if block_size == 0 || max_blocks == 0 || generation == 0 {
        return Err(ExofsError::InvalidArgument);
    }
    let mapping_count_u32 = u32::try_from(mappings.len()).map_err(|_| ExofsError::NoSpace)?;
    let free_count_u32 = u32::try_from(free_extents.len()).map_err(|_| ExofsError::NoSpace)?;
    let max_blocks_usize = usize::try_from(max_blocks).map_err(|_| ExofsError::OffsetOverflow)?;
    let total = block_size
        .checked_mul(max_blocks_usize)
        .ok_or(ExofsError::OffsetOverflow)?;
    let mappings_bytes = mappings
        .len()
        .checked_mul(OBJECT_INDEX_ENTRY_SIZE)
        .ok_or(ExofsError::OffsetOverflow)?;
    let free_bytes = free_extents
        .len()
        .checked_mul(OBJECT_INDEX_FREE_ENTRY_SIZE)
        .ok_or(ExofsError::OffsetOverflow)?;
    let payload_len = OBJECT_INDEX_HEADER_SIZE_V2
        .checked_add(mappings_bytes)
        .and_then(|v| v.checked_add(free_bytes))
        .ok_or(ExofsError::OffsetOverflow)?;
    if payload_len > total {
        return Err(ExofsError::NoSpace);
    }
    let used_blocks = payload_len.div_ceil(block_size).clamp(1, max_blocks_usize);
    let write_len = used_blocks
        .checked_mul(block_size)
        .ok_or(ExofsError::OffsetOverflow)?;
    let mut buf = Vec::new();
    buf.try_reserve(write_len).map_err(|_| ExofsError::NoMemory)?;

    push_u32(&mut buf, OBJECT_INDEX_MAGIC);
    push_u16(&mut buf, OBJECT_INDEX_VERSION_V2);
    push_u16(&mut buf, 0);
    push_u64(&mut buf, generation);
    push_u32(&mut buf, mapping_count_u32);
    push_u32(&mut buf, free_count_u32);
    push_u64(&mut buf, next_lba);
    push_u64(&mut buf, payload_len as u64);
    buf.extend_from_slice(&[0u8; 32]); // placeholder for BLAKE3 checksum

    let mut i = 0usize;
    while i < mappings.len() {
        let (blob_id, mapping) = mappings[i];
        buf.extend_from_slice(blob_id.as_bytes());
        push_u64(&mut buf, mapping.base_lba);
        push_u64(&mut buf, mapping.allocated_blocks);
        push_u64(&mut buf, mapping.size_bytes);
        push_u32(&mut buf, mapping.block_size);
        push_u32(&mut buf, mapping.checksum);
        i = i.wrapping_add(1);
    }

    let mut j = 0usize;
    while j < free_extents.len() {
        push_u64(&mut buf, free_extents[j].base_lba);
        push_u64(&mut buf, free_extents[j].blocks);
        j = j.wrapping_add(1);
    }

    debug_assert_eq!(buf.len(), payload_len);
    let checksum = compute_v2_checksum(&buf, payload_len);
    buf[40..72].copy_from_slice(&checksum);

    buf.resize(write_len, 0);
    Ok(buf)
}

fn deserialize_catalog_v2(buf: &[u8]) -> ExofsResult<Option<ParsedCatalog>> {
    if buf.iter().all(|&b| b == 0) {
        return Ok(None);
    }
    if buf.len() < OBJECT_INDEX_HEADER_SIZE_V2 {
        return Err(ExofsError::CorruptedStructure);
    }
    let magic = read_u32(buf, 0)?;
    if magic != OBJECT_INDEX_MAGIC {
        return Err(ExofsError::InvalidMagic);
    }
    let version = read_u16(buf, 4)?;
    if version != OBJECT_INDEX_VERSION_V2 {
        return Err(ExofsError::IncompatibleVersion);
    }
    let generation = read_u64(buf, 8)?;
    if generation == 0 {
        return Err(ExofsError::CorruptedStructure);
    }
    let mapping_count_u32 = read_u32(buf, 16)?;
    let free_count_u32 = read_u32(buf, 20)?;
    let next_lba = read_u64(buf, 24)?;
    let payload_len_u64 = read_u64(buf, 32)?;

    if payload_len_u64 < OBJECT_INDEX_HEADER_SIZE_V2 as u64 {
        return Err(ExofsError::CorruptedStructure);
    }
    let expected_len = (OBJECT_INDEX_HEADER_SIZE_V2 as u64)
        .checked_add(
            (mapping_count_u32 as u64)
                .checked_mul(OBJECT_INDEX_ENTRY_SIZE as u64)
                .ok_or(ExofsError::CorruptedStructure)?,
        )
        .and_then(|v| {
            v.checked_add(
                (free_count_u32 as u64)
                    .checked_mul(OBJECT_INDEX_FREE_ENTRY_SIZE as u64)?,
            )
        })
        .ok_or(ExofsError::CorruptedStructure)?;
    if expected_len != payload_len_u64 {
        return Err(ExofsError::CorruptedStructure);
    }
    let payload_len = usize::try_from(payload_len_u64).map_err(|_| ExofsError::CorruptedStructure)?;
    if payload_len > buf.len() {
        return Err(ExofsError::CorruptedStructure);
    }

    let expected_checksum = compute_v2_checksum(buf, payload_len);
    if !ct_eq_32(&buf[40..72], &expected_checksum) {
        return Err(ExofsError::ChecksumMismatch);
    }

    let mapping_count = mapping_count_u32 as usize;
    let free_count = free_count_u32 as usize;
    let mut mappings = Vec::new();
    mappings
        .try_reserve(mapping_count)
        .map_err(|_| ExofsError::NoMemory)?;
    let mut off = OBJECT_INDEX_HEADER_SIZE_V2;
    let mut i = 0usize;
    while i < mapping_count {
        let mut id = [0u8; 32];
        id.copy_from_slice(&buf[off..off + 32]);
        off = off.saturating_add(32);
        let mapping = PersistedBlobMapping {
            base_lba: read_u64(buf, off)?,
            allocated_blocks: read_u64(buf, off + 8)?,
            size_bytes: read_u64(buf, off + 16)?,
            block_size: read_u32(buf, off + 24)?,
            checksum: read_u32(buf, off + 28)?,
        };
        off = off.saturating_add(32);
        mappings.push((BlobId(id), mapping));
        i = i.wrapping_add(1);
    }

    let mut free_extents = Vec::new();
    free_extents
        .try_reserve(free_count)
        .map_err(|_| ExofsError::NoMemory)?;
    let mut j = 0usize;
    while j < free_count {
        free_extents.push(FreeExtent {
            base_lba: read_u64(buf, off)?,
            blocks: read_u64(buf, off + 8)?,
        });
        off = off.saturating_add(OBJECT_INDEX_FREE_ENTRY_SIZE);
        j = j.wrapping_add(1);
    }

    Ok(Some(ParsedCatalog {
        mappings,
        free_extents,
        next_lba,
        generation,
        raw_len: payload_len_u64,
    }))
}

fn deserialize_catalog(buf: &[u8]) -> ExofsResult<Option<ParsedCatalog>> {
    if buf.len() < OBJECT_INDEX_HEADER_SIZE {
        return Ok(None);
    }
    let magic = read_u32(buf, 0)?;
    if magic == 0 {
        return Ok(None);
    }
    if magic != OBJECT_INDEX_MAGIC {
        return Err(ExofsError::InvalidMagic);
    }
    let version = read_u16(buf, 4)?;
    if version != OBJECT_INDEX_VERSION {
        return Err(ExofsError::IncompatibleVersion);
    }
    let next_lba = read_u64(buf, 8)?;
    let mapping_count_u32 = read_u32(buf, 16)?;
    let free_count_u32 = read_u32(buf, 20)?;
    let needed_u64 = (OBJECT_INDEX_HEADER_SIZE as u64)
        .checked_add(
            (mapping_count_u32 as u64)
                .checked_mul(OBJECT_INDEX_ENTRY_SIZE as u64)
                .ok_or(ExofsError::CorruptedStructure)?,
        )
        .and_then(|v| {
            v.checked_add(
                (free_count_u32 as u64)
                    .checked_mul(OBJECT_INDEX_FREE_ENTRY_SIZE as u64)?,
            )
        })
        .ok_or(ExofsError::CorruptedStructure)?;
    let needed = usize::try_from(needed_u64).map_err(|_| ExofsError::CorruptedStructure)?;
    if needed > buf.len() {
        return Err(ExofsError::CorruptedStructure);
    }

    let mapping_count = mapping_count_u32 as usize;
    let free_count = free_count_u32 as usize;
    let mut mappings = Vec::new();
    mappings
        .try_reserve(mapping_count)
        .map_err(|_| ExofsError::NoMemory)?;
    let mut off = OBJECT_INDEX_HEADER_SIZE;
    let mut i = 0usize;
    while i < mapping_count {
        let mut id = [0u8; 32];
        id.copy_from_slice(&buf[off..off + 32]);
        off = off.saturating_add(32);
        let mapping = PersistedBlobMapping {
            base_lba: read_u64(buf, off)?,
            allocated_blocks: read_u64(buf, off + 8)?,
            size_bytes: read_u64(buf, off + 16)?,
            block_size: read_u32(buf, off + 24)?,
            checksum: read_u32(buf, off + 28)?,
        };
        off = off.saturating_add(32);
        mappings.push((BlobId(id), mapping));
        i = i.wrapping_add(1);
    }

    let mut free_extents = Vec::new();
    free_extents
        .try_reserve(free_count)
        .map_err(|_| ExofsError::NoMemory)?;
    let mut j = 0usize;
    while j < free_count {
        free_extents.push(FreeExtent {
            base_lba: read_u64(buf, off)?,
            blocks: read_u64(buf, off + 8)?,
        });
        off = off.saturating_add(OBJECT_INDEX_FREE_ENTRY_SIZE);
        j = j.wrapping_add(1);
    }

    Ok(Some(ParsedCatalog {
        mappings,
        free_extents,
        next_lba,
        generation: 0,
        raw_len: needed_u64,
    }))
}

pub(super) fn classify_copy(buf: &[u8], allow_v1: bool) -> ExofsResult<CopyStatus> {
    if buf.iter().all(|&b| b == 0) {
        return Ok(CopyStatus::AllZero);
    }
    if buf.len() < 6 {
        return Ok(CopyStatus::Damaged(ExofsError::CorruptedStructure));
    }
    let magic = read_u32(buf, 0)?;
    if magic != OBJECT_INDEX_MAGIC {
        return Ok(CopyStatus::Damaged(ExofsError::InvalidMagic));
    }
    let version = read_u16(buf, 4)?;
    if version == OBJECT_INDEX_VERSION_V2 {
        match deserialize_catalog_v2(buf) {
            Ok(Some(parsed)) => Ok(CopyStatus::ValidV2(parsed)),
            Ok(None) => Ok(CopyStatus::AllZero),
            Err(ExofsError::NoMemory) => Err(ExofsError::NoMemory),
            Err(e) => Ok(CopyStatus::Damaged(e)),
        }
    } else if version == OBJECT_INDEX_VERSION && allow_v1 {
        match deserialize_catalog(buf) {
            Ok(Some(parsed)) => Ok(CopyStatus::ValidV1(parsed)),
            Ok(None) => Ok(CopyStatus::AllZero),
            Err(ExofsError::NoMemory) => Err(ExofsError::NoMemory),
            Err(e) => Ok(CopyStatus::Damaged(e)),
        }
    } else {
        // One damaged byte is not another version: with the right number, the checksum is good.
        let mut ours = contiguous_buffer(buf.len())?;
        ours.extend_from_slice(buf);
        ours[4..6].copy_from_slice(&OBJECT_INDEX_VERSION_V2.to_le_bytes());
        match deserialize_catalog_v2(&ours) {
            Ok(Some(parsed)) => Ok(CopyStatus::ValidV2(parsed)),
            Err(ExofsError::NoMemory) => Err(ExofsError::NoMemory),
            _ => Ok(CopyStatus::UnknownVersion),
        }
    }
}

/// True if the disk has the header of a catalog, even a damaged one, where ExoFS keeps them.
pub(crate) fn has_catalog(device: &dyn crate::fs::exofs::recovery::boot_recovery::BlockDevice) -> ExofsResult<bool> {
    let mut block = alloc::vec![0u8; device.block_size() as usize];
    for lba in [OBJECT_INDEX_LBA, OBJECT_INDEX_COPY_B_LBA_SMALL, OBJECT_INDEX_COPY_B_LBA_NORMAL] {
        if lba < device.total_blocks() {
            device.read_block(lba, &mut block)?;
            if read_u32(&block, 0)? == OBJECT_INDEX_MAGIC {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

pub(super) fn validate_catalog_entries_against_zones(
    parsed: &ParsedCatalog,
    copy_layout: CatalogCopyLayout,
) -> ExofsResult<()> {
    let mut i = 0usize;
    while i < parsed.mappings.len() {
        let m = parsed.mappings[i].1;
        if m.base_lba.checked_add(m.allocated_blocks).is_none() {
            return Err(ExofsError::CorruptedStructure);
        }
        if ranges_overlap(
            m.base_lba,
            m.allocated_blocks,
            copy_layout.lba_a,
            copy_layout.blocks_a,
        ) || ranges_overlap(
            m.base_lba,
            m.allocated_blocks,
            copy_layout.lba_b,
            copy_layout.blocks_b,
        ) {
            return Err(ExofsError::CorruptedStructure);
        }
        i = i.wrapping_add(1);
    }
    let mut j = 0usize;
    while j < parsed.free_extents.len() {
        let ext = parsed.free_extents[j];
        if ext.base_lba.checked_add(ext.blocks).is_none() {
            return Err(ExofsError::CorruptedStructure);
        }
        if ranges_overlap(
            ext.base_lba,
            ext.blocks,
            copy_layout.lba_a,
            copy_layout.blocks_a,
        ) || ranges_overlap(
            ext.base_lba,
            ext.blocks,
            copy_layout.lba_b,
            copy_layout.blocks_b,
        ) {
            return Err(ExofsError::CorruptedStructure);
        }
        j = j.wrapping_add(1);
    }
    Ok(())
}
