//! Reads the catalog at boot: the good copy, or what can be found of a damaged one.

use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use crate::fs::exofs::core::{ExofsError, ExofsResult};
use crate::fs::exofs::storage::{layout, virtio_adapter};

#[cfg(test)]
use crate::fs::exofs::test_support::TestUnwrapExt;
use super::format::{
    CopyStatus, OBJECT_INDEX_MAGIC, OBJECT_INDEX_VERSION, classify_copy, read_u16, read_u32,
    validate_catalog_entries_against_zones,
};
use super::persist::{CatalogState, PERSIST_LOCK, read_catalog_copy};
use super::store::OBJECT_STORE;
use super::zones::{CopyId, LAST_GEOMETRY, catalog_copy_params};

pub(super) static CATALOG_LOADED: AtomicBool = AtomicBool::new(false);
pub(super) static CATALOG_LOAD_FAILED: AtomicBool = AtomicBool::new(false);
/// Contents found one by one because both copies of the catalog were damaged.
static CONTENTS_SALVAGED: AtomicU64 = AtomicU64::new(0);

/// Number of contents found again at start, 0 if the catalog was good.
pub fn contents_salvaged() -> u64 {
    CONTENTS_SALVAGED.load(Ordering::Acquire)
}

/// True once [`room_for`] has nothing to read from the disk any more.
pub(crate) fn is_ready() -> bool {
    !virtio_adapter::has_global_disk()
        || CATALOG_LOADED.load(Ordering::Acquire) && !CATALOG_LOAD_FAILED.load(Ordering::Acquire) && LAST_GEOMETRY.lock().0 != 0
}

pub(super) fn ensure_catalog_loaded() -> ExofsResult<()> {
    if CATALOG_LOAD_FAILED.load(Ordering::Acquire) {
        return Err(ExofsError::InvalidState);
    }
    if CATALOG_LOADED.load(Ordering::Acquire) || !virtio_adapter::has_global_disk() {
        return Ok(());
    }
    load_catalog_from_global_disk().map(|_| ())
}

pub fn load_catalog_from_global_disk() -> ExofsResult<bool> {
    match load_catalog_from_global_disk_inner() {
        Ok(v) => Ok(v),
        Err(e) => {
            CATALOG_LOAD_FAILED.store(true, Ordering::Release);
            Err(e)
        }
    }
}

fn load_catalog_from_global_disk_inner() -> ExofsResult<bool> {
    if !virtio_adapter::has_global_disk() {
        return Ok(false);
    }

    let (loaded, new_state, emit_recovery_trace) = virtio_adapter::with_global_disk(|device| {
        let block_size_u32 = device.block_size();
        let block_size = block_size_u32 as usize;
        if block_size == 0 {
            return Err(ExofsError::InvalidSize);
        }
        let disk_size = device.total_blocks().saturating_mul(block_size_u32 as u64);
        let heap_end = layout::heap_end_lba(disk_size, block_size_u32 as u64);
        let Some(copy_layout) = heap_end.and_then(catalog_copy_params) else {
            // Disk below MIN_DISK_SIZE with heap_end_lba <= 192: no space for Copy B.
            // Allow virgin load (if blank) so any write cleanly fails with NoSpace.
            return Ok((
                None,
                CatalogState {
                    durable: None,
                    written: None,
                    next_gen: 1,
                    is_small_volume: true,
                    copy_a_outdated: true,
                    v1_raw_len: None,
                },
                false,
            ));
        };

        let buf_a = read_catalog_copy(device, block_size, copy_layout.lba_a, copy_layout.blocks_a)?;
        let buf_b = read_catalog_copy(device, block_size, copy_layout.lba_b, copy_layout.blocks_b)?;

        let status_b = classify_copy(&buf_b, false)?;

        // On a small volume, a legacy v1 catalog may span beyond the first 64
        // blocks into LBA 128..192. Only assemble the combined 128-block buffer
        // when Copy B is neither a valid v2 copy nor an unknown version.
        let mut status_a = classify_copy(&buf_a, true)?;
        if copy_layout.is_small_volume
            && matches!(status_a, CopyStatus::Damaged(ExofsError::CorruptedStructure))
            && !matches!(status_b, CopyStatus::ValidV2(_) | CopyStatus::UnknownVersion)
            && buf_a.len() >= 6
            && read_u32(&buf_a, 0)? == OBJECT_INDEX_MAGIC
            && read_u16(&buf_a, 4)? == OBJECT_INDEX_VERSION
        {
            let combined_len = buf_a
                .len()
                .checked_add(buf_b.len())
                .ok_or(ExofsError::OffsetOverflow)?;
            let mut combined = Vec::new();
            combined
                .try_reserve(combined_len)
                .map_err(|_| ExofsError::NoMemory)?;
            combined.extend_from_slice(&buf_a);
            combined.extend_from_slice(&buf_b);
            status_a = classify_copy(&combined, true)?;
        }

        if matches!(status_a, CopyStatus::UnknownVersion)
            || matches!(status_b, CopyStatus::UnknownVersion)
        {
            return Err(ExofsError::IncompatibleVersion);
        }

        let (selected, state, recovery_trace) = match (status_a, status_b) {
            (CopyStatus::ValidV2(a), CopyStatus::ValidV2(b)) => {
                let (copy, chosen) = if b.generation > a.generation {
                    (CopyId::B, b)
                } else {
                    (CopyId::A, a)
                };
                let next_gen = chosen
                    .generation
                    .checked_add(1)
                    .ok_or(ExofsError::OffsetOverflow)?;
                (
                    Some(chosen),
                    CatalogState {
                        durable: Some((copy, next_gen - 1)),
                        written: None,
                        next_gen,
                        is_small_volume: copy_layout.is_small_volume,
                        copy_a_outdated: false,
                        v1_raw_len: None,
                    },
                    false,
                )
            }
            (CopyStatus::ValidV2(a), CopyStatus::AllZero | CopyStatus::Damaged(_)) => {
                let next_gen = a
                    .generation
                    .checked_add(1)
                    .ok_or(ExofsError::OffsetOverflow)?;
                (
                    Some(a),
                    CatalogState {
                        durable: Some((CopyId::A, next_gen - 1)),
                        written: None,
                        next_gen,
                        is_small_volume: copy_layout.is_small_volume,
                        copy_a_outdated: false,
                        v1_raw_len: None,
                    },
                    true,
                )
            }
            (CopyStatus::AllZero, CopyStatus::ValidV2(b)) => {
                let next_gen = b
                    .generation
                    .checked_add(1)
                    .ok_or(ExofsError::OffsetOverflow)?;
                (
                    Some(b),
                    CatalogState {
                        durable: Some((CopyId::B, next_gen - 1)),
                        written: None,
                        next_gen,
                        is_small_volume: copy_layout.is_small_volume,
                        copy_a_outdated: true,
                        v1_raw_len: None,
                    },
                    false,
                )
            }
            (CopyStatus::ValidV1(a), CopyStatus::ValidV2(b)) => {
                let next_gen = b
                    .generation
                    .checked_add(1)
                    .ok_or(ExofsError::OffsetOverflow)?;
                let a_raw_len = a.raw_len;
                (
                    Some(b),
                    CatalogState {
                        durable: Some((CopyId::B, next_gen - 1)),
                        written: None,
                        next_gen,
                        is_small_volume: copy_layout.is_small_volume,
                        copy_a_outdated: true,
                        v1_raw_len: Some(a_raw_len),
                    },
                    false,
                )
            }
            (CopyStatus::Damaged(_), CopyStatus::ValidV2(b)) => {
                let next_gen = b
                    .generation
                    .checked_add(1)
                    .ok_or(ExofsError::OffsetOverflow)?;
                (
                    Some(b),
                    CatalogState {
                        durable: Some((CopyId::B, next_gen - 1)),
                        written: None,
                        next_gen,
                        is_small_volume: copy_layout.is_small_volume,
                        copy_a_outdated: false,
                        v1_raw_len: None,
                    },
                    true,
                )
            }
            (CopyStatus::ValidV1(a), CopyStatus::AllZero | CopyStatus::Damaged(_)) => {
                let raw_len = a.raw_len;
                (
                    Some(a),
                    CatalogState {
                        durable: Some((CopyId::A, 0)),
                        written: None,
                        next_gen: 1,
                        is_small_volume: copy_layout.is_small_volume,
                        copy_a_outdated: true,
                        v1_raw_len: Some(raw_len),
                    },
                    false,
                )
            }
            (status_a @ (CopyStatus::AllZero | CopyStatus::Damaged(_)), CopyStatus::AllZero | CopyStatus::Damaged(_)) => {
                let salvaged = match heap_end {
                    Some(heap_end) => super::super::catalog_salvage::salvage(device, [&buf_a, &buf_b], copy_layout, heap_end)?,
                    None => None,
                };
                if let (CopyStatus::Damaged(error), None) = (&status_a, &salvaged) {
                    return Err(*error);
                }
                if let Some(salvaged) = &salvaged {
                    CONTENTS_SALVAGED.store(salvaged.mappings.len() as u64, Ordering::Release);
                }
                // Both copies are written again by the next save.
                let next_gen = salvaged.as_ref().map_or(1, |salvaged| salvaged.generation + 1);
                let state = CatalogState {
                    durable: None,
                    written: None,
                    next_gen,
                    is_small_volume: copy_layout.is_small_volume,
                    copy_a_outdated: true,
                    v1_raw_len: None,
                };
                (salvaged, state, false)
            }
            (CopyStatus::UnknownVersion, _)
            | (_, CopyStatus::UnknownVersion)
            | (_, CopyStatus::ValidV1(_)) => {
                return Err(ExofsError::IncompatibleVersion);
            }
        };

        if let Some(ref parsed) = selected {
            validate_catalog_entries_against_zones(parsed, copy_layout)?;
        }

        Ok((
            selected.map(|p| (p.mappings, p.free_extents, p.next_lba, heap_end)),
            state,
            recovery_trace,
        ))
    })?;

    {
        let mut persist = PERSIST_LOCK.lock();
        if let Some((mappings, free_extents, next_lba, heap_end)) = loaded {
            OBJECT_STORE.replace_catalog(mappings, free_extents, next_lba, heap_end)?;
        }
        *persist = new_state;
        CATALOG_LOADED.store(true, Ordering::Release);
    }

    if emit_recovery_trace {
        crate::fs::exofs::platform::boot_trace_pair(b'#', b'R');
    }

    Ok(true)
}
