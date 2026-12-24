//! catalog_salvage.rs — Both copies of the catalog are damaged: finds the files one by one.
//!
//! The catalog says where each content is, how long it is, and its checksum. When a copy as a whole can
//! no longer be trusted, each of its entries still can: it is good if the blocks that it points to
//! give the checksum that it announces. What cannot be proved is not taken.

use alloc::collections::BTreeMap;
use alloc::vec::Vec;

use super::object_store::{
    blocks_for, data_lba_start, read_content, CatalogCopyLayout, FreeExtent, ParsedCatalog, PersistedBlobMapping,
    OBJECT_INDEX_ENTRY_SIZE, OBJECT_INDEX_HEADER_SIZE_V2,
};
use crate::fs::exofs::core::{BlobId, ExofsError, ExofsResult};
use crate::fs::exofs::recovery::boot_recovery::BlockDevice;

fn number<const N: usize>(bytes: &[u8], at: usize) -> [u8; N] {
    let mut out = [0; N];
    out.copy_from_slice(&bytes[at..at + N]);
    out
}

/// Generation written in the header of a copy. It may be damaged: only used to choose between two
/// proved entries, and to number the next copy.
fn generation(copy: &[u8]) -> u64 {
    if copy.len() < 16 { 0 } else { u64::from_le_bytes(number(copy, 8)) }
}

fn entry(bytes: &[u8]) -> (BlobId, PersistedBlobMapping) {
    let mapping = PersistedBlobMapping {
        base_lba: u64::from_le_bytes(number(bytes, 32)),
        allocated_blocks: u64::from_le_bytes(number(bytes, 40)),
        size_bytes: u64::from_le_bytes(number(bytes, 48)),
        block_size: u32::from_le_bytes(number(bytes, 56)),
        checksum: u32::from_le_bytes(number(bytes, 60)),
    };
    (BlobId(number(bytes, 0)), mapping)
}

/// True if the entry is possible, and its content is the one that was saved.
fn is_proved(device: &dyn BlockDevice, blob: &BlobId, mapping: PersistedBlobMapping, first: u64, end: u64) -> ExofsResult<bool> {
    let block_size = device.block_size();
    let Some(last) = mapping.base_lba.checked_add(mapping.allocated_blocks) else { return Ok(false) };
    let fits = mapping.block_size == block_size
        && blocks_for(mapping.size_bytes, block_size.into()).is_ok_and(|needed| needed <= mapping.allocated_blocks)
        && (mapping.allocated_blocks == 0 || mapping.base_lba >= first && last <= end)
        // An empty file has no block: this one had something in it.
        && (mapping.size_bytes != 0 || mapping.allocated_blocks == 0);
    if !fits || mapping.size_bytes != 0 && mapping.checksum == 0 {
        return Ok(false);
    }
    match read_content(device, blob, mapping, |_| Ok(())) {
        Ok(()) => Ok(true),
        Err(ExofsError::NoMemory) => Err(ExofsError::NoMemory),
        // Not the right bytes, or a block that cannot be read: this content is lost, not the others.
        Err(_) => Ok(false),
    }
}

/// Builds a catalog with the entries of `copies` that are proved, `None` without any. Nothing is
/// written: the next save does it.
pub(super) fn salvage(
    device: &dyn BlockDevice,
    copies: [&[u8]; 2],
    layout: CatalogCopyLayout,
    heap_end: u64,
) -> ExofsResult<Option<ParsedCatalog>> {
    let first = data_lba_start(heap_end).max(layout.lba_a + layout.blocks_a).max(layout.lba_b + layout.blocks_b);
    // The most recent copy first: of two versions of a file, both still there, it has the last one.
    let mut copies = copies;
    copies.sort_by_key(|copy| core::cmp::Reverse(generation(copy)));

    let mut found: BTreeMap<BlobId, PersistedBlobMapping> = BTreeMap::new();
    // First block and end of what is taken, by first block.
    let mut taken: BTreeMap<u64, u64> = BTreeMap::new();
    for copy in copies {
        for bytes in copy.get(OBJECT_INDEX_HEADER_SIZE_V2..).unwrap_or_default().chunks_exact(OBJECT_INDEX_ENTRY_SIZE) {
            let (blob, mapping) = entry(bytes);
            if bytes.iter().all(|&byte| byte == 0) || found.contains_key(&blob) {
                continue;
            }
            let (base, end) = (mapping.base_lba, mapping.base_lba.saturating_add(mapping.allocated_blocks));
            let is_taken = mapping.allocated_blocks != 0
                && taken.range(..end).next_back().is_some_and(|(_, &other_end)| other_end > base);
            if is_taken || !is_proved(device, &blob, mapping, first, heap_end)? {
                continue;
            }
            if mapping.allocated_blocks != 0 {
                taken.insert(base, end);
            }
            found.insert(blob, mapping);
        }
    }
    if found.is_empty() {
        return Ok(None);
    }

    // Everything between the contents is free.
    let mut free_extents = Vec::new();
    free_extents.try_reserve_exact(taken.len() + 1).map_err(|_| ExofsError::NoMemory)?;
    let mut next_lba = first;
    for (&base, &end) in &taken {
        if base > next_lba {
            free_extents.push(FreeExtent { base_lba: next_lba, blocks: base - next_lba });
        }
        next_lba = end;
    }
    let mut mappings = Vec::new();
    mappings.try_reserve_exact(found.len()).map_err(|_| ExofsError::NoMemory)?;
    mappings.extend(found);
    // A damaged number could be the last one possible: no room would be left to count.
    let generation = generation(copies[0]).clamp(1, u64::MAX / 2);
    let raw_len = (OBJECT_INDEX_HEADER_SIZE_V2 + mappings.len() * OBJECT_INDEX_ENTRY_SIZE) as u64;
    Ok(Some(ParsedCatalog { mappings, free_extents, next_lba, generation, raw_len }))
}
