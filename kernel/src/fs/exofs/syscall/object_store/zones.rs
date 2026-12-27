//! Where the catalog and the contents are on the disk, and what is reserved.

use crate::fs::exofs::core::{BlobId, ExofsError, ExofsResult};
use crate::fs::exofs::storage::{layout, virtio_adapter};
use crate::scheduler::sync::spinlock::SpinLock;

#[cfg(test)]
use crate::fs::exofs::test_support::TestUnwrapExt;
use super::extents::{FreeExtent, ObjectStoreInner};
use super::store::OBJECT_STORE;

const DATA_LBA_START: u64 = 2048;
const RESERVED_LBA_END: u64 = 0x0301;
pub(super) const OBJECT_INDEX_LBA: u64 = 64;
const OBJECT_INDEX_BLOCKS: u64 = 128;
pub(super) const OBJECT_INDEX_COPY_B_LBA_NORMAL: u64 = 192;
pub(super) const OBJECT_INDEX_COPY_B_LBA_SMALL: u64 = 128;
const OBJECT_INDEX_BLOCKS_HALF: u64 = 64;
const SMALL_VOLUME_THRESHOLD_LBA: u64 = RESERVED_LBA_END;
const OBJECT_INDEX_MIN_HEAP_END_LBA: u64 = OBJECT_INDEX_LBA + OBJECT_INDEX_BLOCKS;
const ZERO_PENDING_PREFIX: [u8; 24] = [0xFF; 24];
/// Blocks that files leave to the system on an ordinary disk (128 KiB).
const SYSTEM_RESERVE_BLOCKS: u64 = 32;

pub(crate) fn is_zero_pending_marker(blob_id: &BlobId) -> bool {
    blob_id.as_bytes()[..24] == ZERO_PENDING_PREFIX
}

pub(crate) fn zero_pending_marker_for_lba(start_lba: u64) -> BlobId {
    let mut bytes = [0xFF; 32];
    bytes[24..32].copy_from_slice(&start_lba.to_le_bytes());
    BlobId(bytes)
}

pub(super) fn zero_pending_lba_from_marker(blob_id: &BlobId) -> u64 {
    let b = blob_id.as_bytes();
    u64::from_le_bytes([b[24], b[25], b[26], b[27], b[28], b[29], b[30], b[31]])
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CopyId {
    A,
    B,
}

impl CopyId {
    pub(super) const fn other(self) -> Self {
        match self {
            Self::A => Self::B,
            Self::B => Self::A,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in super::super) struct CatalogCopyLayout {
    pub(in super::super) lba_a: u64,
    pub(in super::super) blocks_a: u64,
    pub(in super::super) lba_b: u64,
    pub(in super::super) blocks_b: u64,
    pub(super) is_small_volume: bool,
}

impl CatalogCopyLayout {
    pub(super) const fn lba_for(self, copy: CopyId) -> u64 {
        match copy {
            CopyId::A => self.lba_a,
            CopyId::B => self.lba_b,
        }
    }
}

pub(super) fn catalog_copy_params(heap_end_lba: u64) -> Option<CatalogCopyLayout> {
    if heap_end_lba > SMALL_VOLUME_THRESHOLD_LBA {
        Some(CatalogCopyLayout {
            lba_a: OBJECT_INDEX_LBA,
            blocks_a: OBJECT_INDEX_BLOCKS,
            lba_b: OBJECT_INDEX_COPY_B_LBA_NORMAL,
            blocks_b: OBJECT_INDEX_BLOCKS,
            is_small_volume: false,
        })
    } else if heap_end_lba > OBJECT_INDEX_MIN_HEAP_END_LBA {
        Some(CatalogCopyLayout {
            lba_a: OBJECT_INDEX_LBA,
            blocks_a: OBJECT_INDEX_BLOCKS_HALF,
            lba_b: OBJECT_INDEX_COPY_B_LBA_SMALL,
            blocks_b: OBJECT_INDEX_BLOCKS_HALF,
            is_small_volume: true,
        })
    } else {
        None
    }
}

/// What the writers need to know about the disk.
#[derive(Debug, Clone, Copy)]
pub(crate) struct DiskGeometry {
    pub block_size: u32,
    pub heap_end: u64,
    /// Size of one catalog copy.
    pub catalog_bytes: u64,
}

/// Block size and end of the data area, as last read: a program that writes must not wait for the disk, that
/// may be busy with a save, to know how much room is left.
pub(super) static LAST_GEOMETRY: SpinLock<(u32, u64)> = SpinLock::new((0, 0));

pub(super) fn system_reserve(heap_end: u64) -> u64 {
    SYSTEM_RESERVE_BLOCKS.min((heap_end - data_lba_start(heap_end)) / 32)
}

pub(super) fn disk_geometry() -> ExofsResult<DiskGeometry> {
    virtio_adapter::with_global_disk(|device| {
        let block_size = device.block_size();
        if block_size == 0 {
            return Err(ExofsError::InvalidSize);
        }
        let disk_size = device.total_blocks().saturating_mul(block_size as u64);
        let heap_end =
            layout::heap_end_lba(disk_size, block_size as u64).ok_or(ExofsError::NoSpace)?;
        let copies = catalog_copy_params(heap_end).ok_or(ExofsError::NoSpace)?;
        *LAST_GEOMETRY.lock() = (block_size, heap_end);
        Ok(DiskGeometry {
            block_size,
            heap_end,
            catalog_bytes: copies.blocks_a.min(copies.blocks_b) * block_size as u64,
        })
    })
}

pub(super) fn clamp_extent(base_lba: u64, blocks: u64, heap_end: Option<u64>) -> Option<FreeExtent> {
    if blocks == 0 {
        return None;
    }
    let clamped_blocks = match heap_end {
        Some(end) => {
            if base_lba >= end {
                return None;
            }
            blocks.min(end - base_lba)
        }
        None => blocks,
    };
    if clamped_blocks == 0 {
        None
    } else {
        Some(FreeExtent {
            base_lba,
            blocks: clamped_blocks,
        })
    }
}

pub(super) fn ranges_overlap(a_start: u64, a_count: u64, b_start: u64, b_count: u64) -> bool {
    if a_count == 0 || b_count == 0 {
        return false;
    }
    let a_end = a_start.saturating_add(a_count);
    let b_end = b_start.saturating_add(b_count);
    a_start < b_end && b_start < a_end
}

/// Returns true if any live blob OR pending zero range overlaps `[lba, lba + count)`.
/// Called under `ObjectStoreInner` lock.
pub(super) fn reserved_zone_occupied(inner: &ObjectStoreInner, lba: u64, count: u64) -> bool {
    if count == 0 {
        return false;
    }
    for mapping in inner.map.values() {
        if ranges_overlap(mapping.base_lba, mapping.allocated_blocks, lba, count) {
            return true;
        }
    }
    let mut i = 0usize;
    while i < inner.pending_zero_ranges.len() {
        let (base, len) = inner.pending_zero_ranges[i];
        if ranges_overlap(base, len, lba, count) {
            return true;
        }
        i = i.wrapping_add(1);
    }
    false
}

pub(crate) fn is_slot_c_occupied() -> bool {
    if !virtio_adapter::has_global_disk() {
        return false;
    }
    match virtio_adapter::with_global_disk(|device| {
        let block_size = device.block_size() as u64;
        if block_size == 0 {
            return Ok(false);
        }
        let disk_size = device.total_blocks().saturating_mul(block_size);
        let Some(slot_c_lba) = layout::heap_end_lba(disk_size, block_size) else {
            return Ok(false);
        };
        let count = layout::EPOCH_SLOT_SIZE.div_ceil(block_size).max(1);
        Ok(OBJECT_STORE.is_reserved_zone_occupied(slot_c_lba, count))
    }) {
        Ok(occupied) => occupied,
        // Global disk unregistered concurrently between has_global_disk and lock.
        Err(_) => false,
    }
}

pub(crate) fn is_sb_mirror_end_occupied() -> bool {
    if !virtio_adapter::has_global_disk() {
        return false;
    }
    match virtio_adapter::with_global_disk(|device| {
        let block_size = device.block_size() as u64;
        if block_size == 0 {
            return Ok(false);
        }
        let disk_size = device.total_blocks().saturating_mul(block_size);
        let Ok(sb_end_off) = layout::superblock_mirror_end(disk_size) else {
            return Ok(false);
        };
        let sb_end_lba = sb_end_off.0 / block_size;
        let count = layout::SUPERBLOCK_SIZE.div_ceil(block_size).max(1);
        Ok(OBJECT_STORE.is_reserved_zone_occupied(sb_end_lba, count))
    }) {
        Ok(occupied) => occupied,
        // Global disk unregistered concurrently between has_global_disk and lock.
        Err(_) => false,
    }
}

pub(super) fn current_disk_heap_end_lba() -> Option<u64> {
    if !virtio_adapter::has_global_disk() {
        return None;
    }
    match virtio_adapter::with_global_disk(|device| {
        let block_size = device.block_size() as u64;
        let disk_size = device.total_blocks().saturating_mul(block_size);
        Ok(layout::heap_end_lba(disk_size, block_size))
    }) {
        Ok(bound) => bound,
        // Global disk unregistered concurrently between has_global_disk and lock.
        Err(_) => None,
    }
}

pub(in super::super) fn data_lba_start(heap_end_lba: u64) -> u64 {
    if heap_end_lba > DATA_LBA_START {
        DATA_LBA_START
    } else if heap_end_lba > RESERVED_LBA_END {
        RESERVED_LBA_END
    } else if heap_end_lba > OBJECT_INDEX_LBA.saturating_add(OBJECT_INDEX_BLOCKS) {
        OBJECT_INDEX_LBA.saturating_add(OBJECT_INDEX_BLOCKS)
    } else {
        1
    }
}

pub(in super::super) fn blocks_for(size_bytes: u64, block_size: u64) -> ExofsResult<u64> {
    if block_size == 0 {
        return Err(ExofsError::InvalidSize);
    }
    if size_bytes == 0 {
        return Ok(0);
    }
    size_bytes
        .checked_add(block_size.saturating_sub(1))
        .map(|n| n / block_size)
        .ok_or(ExofsError::OffsetOverflow)
}
