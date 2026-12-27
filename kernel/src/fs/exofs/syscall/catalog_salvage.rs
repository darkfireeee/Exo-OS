//! catalog_salvage.rs — Both copies of the catalog are damaged: finds the files one by one.
//!
//! The catalog says where each content is, how long it is, and its checksum. When a copy as a whole can
//! no longer be trusted, each of its entries still can: it is good if the blocks that it points to
//! give the checksum that it announces. What cannot be proved is not taken.

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::vec::Vec;

use super::object_store::{
    blocks_for, data_lba_start, read_content, CatalogCopyLayout, FreeExtent, ParsedCatalog, PersistedBlobMapping,
    OBJECT_INDEX_ENTRY_SIZE, OBJECT_INDEX_HEADER_SIZE_V2,
};
use super::{attributes, blob_names};
use crate::fs::exofs::core::types::object_id_from_blob_id;
use crate::fs::exofs::core::{BlobId, ExofsError, ExofsResult};
use crate::fs::exofs::path::path_index::{for_each_raw_name, is_directory_list};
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
fn is_proved(device: &dyn BlockDevice, mapping: PersistedBlobMapping, first: u64, end: u64) -> ExofsResult<bool> {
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
    match read_content(device, mapping, |_| Ok(())) {
        Ok(()) => Ok(true),
        Err(ExofsError::NoMemory) => Err(ExofsError::NoMemory),
        // Not the right bytes, or a block that cannot be read: this content is lost, not the others.
        Err(_) => Ok(false),
    }
}

/// Identifiers that the directories among `found` give to their files.
fn named(device: &dyn BlockDevice, found: &BTreeMap<BlobId, PersistedBlobMapping>) -> ExofsResult<BTreeSet<[u8; 32]>> {
    let mut named = BTreeSet::new();
    for &mapping in found.values() {
        let mut list: Vec<u8> = Vec::new();
        let read = read_content(device, mapping, |part| {
            if list.is_empty() && !is_directory_list(part) {
                // A file: nothing more of it is read.
                return Err(ExofsError::WrongObjectKind);
            }
            list.try_reserve(part.len()).map_err(|_| ExofsError::NoMemory)?;
            list.extend_from_slice(part);
            Ok(())
        });
        match read {
            Ok(()) => {
                // A list that ends too early still has the names before its end.
                let _ = for_each_raw_name(&list, |_, object, _| {
                    named.insert(object.0);
                });
            }
            Err(ExofsError::NoMemory) => return Err(ExofsError::NoMemory),
            Err(_) => {}
        }
    }
    Ok(named)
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
    // The two copies give the same content two identifiers, that its checksum does not cover: one of them is damaged.
    let mut rivals: Vec<(BlobId, BlobId)> = Vec::new();
    for copy in copies {
        for bytes in copy.get(OBJECT_INDEX_HEADER_SIZE_V2..).unwrap_or_default().chunks_exact(OBJECT_INDEX_ENTRY_SIZE) {
            let (blob, mapping) = entry(bytes);
            if bytes.iter().all(|&byte| byte == 0) || found.contains_key(&blob) {
                continue;
            }
            let (base, end) = (mapping.base_lba, mapping.base_lba.saturating_add(mapping.allocated_blocks));
            let is_taken = mapping.allocated_blocks != 0
                && taken.range(..end).next_back().is_some_and(|(_, &other_end)| other_end > base);
            if is_taken {
                if let Some((&other, _)) = found.iter().find(|(_, other)| **other == mapping) {
                    rivals.try_reserve(1).map_err(|_| ExofsError::NoMemory)?;
                    rivals.push((other, blob));
                }
                continue;
            }
            if !is_proved(device, mapping, first, heap_end)? {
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

    if !rivals.is_empty() {
        let named = named(device, &found)?;
        let is_known = |blob: &BlobId| {
            *blob == blob_names::root_directory()
                || attributes::is_record(blob)
                || crate::security::activity::on_disk::is_record(blob)
                || blob_names::is_record(blob)
                || named.contains(&blob.0)
                || named.contains(&object_id_from_blob_id(blob).0)
        };
        for (blob, other) in rivals {
            if is_known(&other) && !is_known(&blob) && !found.contains_key(&other) {
                if let Some(mapping) = found.remove(&blob) {
                    found.insert(other, mapping);
                }
            }
        }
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
