//! The disk, full or not, and its raw records.

use alloc::sync::Arc;
use alloc::vec::Vec;

use super::super::support::{install_mock_disk, reset_state, MockBlockDevice};
use crate::fs::exofs::cache::blob_cache::BLOB_CACHE;
use crate::fs::exofs::core::{
    BlobId, DiskOffset, EpochFlags, EpochId, ExofsError, ExofsResult, ObjectId,
};
use crate::fs::exofs::epoch::epoch_barriers::register_nvme_flush_fn;
use crate::fs::exofs::epoch::epoch_record::EpochRecord;
use crate::fs::exofs::recovery::boot_recovery::boot_recovery_sequence;
use crate::fs::exofs::storage::superblock::ExoSuperblockDisk;
use crate::fs::exofs::storage::superblock_backup::{self, MirrorReadResult};
use crate::fs::exofs::storage::virtio_adapter;
use crate::fs::exofs::syscall::epoch_commit::reset_epoch_counter;
use crate::fs::exofs::syscall::object_fd::OBJECT_TABLE;
use crate::fs::exofs::syscall::object_store::{self, PersistedBlobMapping, OBJECT_STORE};

pub(super) const BLOCK_SIZE_512: u32 = 512;
pub(super) const BLOCKS_16_MIB_512: usize = 32_768;
pub(super) const BLOCK_SIZE_4K: u32 = 4096;
pub(super) const BLOCKS_16_MIB_4K: usize = 4_096;
pub(super) const DISK_SIZE_16_MIB: u64 = 16 * 1024 * 1024;
pub(super) const HEAP_END_LBA_4K: u64 = 4_094;
pub(super) const HEAP_END_LBA_512: u64 = 32_752;

const TEST_CATALOG_LBA: u64 = 64;
const TEST_CATALOG_BLOCKS: usize = 128;
const TEST_CATALOG_MAGIC: u32 = 0x4558_4F49;
const TEST_CATALOG_VERSION: u16 = 1;
const TEST_CATALOG_HEADER_SIZE: usize = 32;
const TEST_CATALOG_ENTRY_SIZE: usize = 64;
const TEST_CATALOG_FREE_ENTRY_SIZE: usize = 16;

pub(super) fn setup_disk(block_size: u32, blocks: usize) -> Arc<MockBlockDevice> {
    reset_state();
    reset_epoch_counter();
    let dev = install_mock_disk(block_size, blocks);
    register_nvme_flush_fn(virtio_adapter::flush_global_disk);
    dev
}

pub(super) fn teardown() {
    reset_state();
    reset_epoch_counter();
}

pub(super) fn simulate_reboot() {
    BLOB_CACHE.flush_all_force();
    OBJECT_TABLE.reset_all();
    OBJECT_STORE.reset_all();
    reset_epoch_counter();
    boot_recovery_sequence().expect("boot_recovery_sequence failed on reboot");
}

pub(super) fn test_blob_id(tag: u64) -> BlobId {
    let mut seed = [0u8; 16];
    seed[..8].copy_from_slice(b"HB_TEST_");
    seed[8..16].copy_from_slice(&tag.to_le_bytes());
    BlobId::from_bytes_blake3(&seed)
}

pub(super) fn read_slot_record(offset: DiskOffset) -> Option<EpochRecord> {
    let data = virtio_adapter::read_at_offset(offset, 104).ok()?;
    if data.len() != 104 {
        return None;
    }
    let mut buf = [0u8; 104];
    buf.copy_from_slice(&data);
    EpochRecord::from_bytes(&buf).ok().flatten()
}

pub(super) fn write_slot_record(offset: DiskOffset, epoch_id: u64) {
    let rec = EpochRecord::new(
        EpochId(epoch_id),
        EpochFlags::COMMITTED,
        epoch_id.saturating_mul(100),
        ObjectId([epoch_id as u8; 32]),
        DiskOffset(1024 * 1024),
        DiskOffset::ZERO,
    );
    virtio_adapter::write_at_offset(offset, &rec.to_bytes()).expect("write_slot_record failed");
}

pub(super) fn write_superblock_with_uuid_and_epoch(disk_size: u64, uuid: [u8; 16], epoch_current: u64) {
    let mut sb = ExoSuperblockDisk::new_volume(disk_size, b"exofs-hb", uuid, 1);
    sb.epoch_current = epoch_current;
    sb.finalize();
    let write_fn = |data: &[u8], offset: DiskOffset| -> ExofsResult<usize> {
        virtio_adapter::write_at_offset(offset, data)
    };
    superblock_backup::write_superblock_mirrors(&sb, disk_size, false, &write_fn)
        .expect("write_superblock_mirrors failed");
}

pub(super) fn read_all_sb_mirrors(disk_size: u64, skip_mirror_end: bool) -> [MirrorReadResult; 3] {
    let read_fn = |offset: DiskOffset, buf: &mut [u8]| -> ExofsResult<usize> {
        let data = virtio_adapter::read_at_offset(offset, buf.len())?;
        buf.copy_from_slice(&data);
        Ok(data.len())
    };
    superblock_backup::read_all_mirrors(disk_size, skip_mirror_end, &read_fn)
        .expect("read_all_mirrors failed")
}

/// Writes an on-disk object catalog directly to the catalog blocks (LBA 64..192),
/// bypassing allocator bounds so legacy pre-fix disk states can be constructed.
pub(super) fn write_raw_catalog(
    mappings: &[(BlobId, PersistedBlobMapping)],
    free_extents: &[(u64, u64)],
    next_lba: u64,
    block_size: usize,
) {
    let used = TEST_CATALOG_HEADER_SIZE
        + mappings.len() * TEST_CATALOG_ENTRY_SIZE
        + free_extents.len() * TEST_CATALOG_FREE_ENTRY_SIZE;
    let total = block_size * TEST_CATALOG_BLOCKS;
    assert!(used <= total, "raw catalog exceeds 128 blocks");

    let mut buf = Vec::with_capacity(total);
    buf.extend_from_slice(&TEST_CATALOG_MAGIC.to_le_bytes());
    buf.extend_from_slice(&TEST_CATALOG_VERSION.to_le_bytes());
    buf.extend_from_slice(&0u16.to_le_bytes());
    buf.extend_from_slice(&next_lba.to_le_bytes());
    buf.extend_from_slice(&(mappings.len() as u32).to_le_bytes());
    buf.extend_from_slice(&(free_extents.len() as u32).to_le_bytes());
    buf.extend_from_slice(&0u64.to_le_bytes());

    for (blob_id, m) in mappings {
        buf.extend_from_slice(blob_id.as_bytes());
        buf.extend_from_slice(&m.base_lba.to_le_bytes());
        buf.extend_from_slice(&m.allocated_blocks.to_le_bytes());
        buf.extend_from_slice(&m.size_bytes.to_le_bytes());
        buf.extend_from_slice(&m.block_size.to_le_bytes());
        buf.extend_from_slice(&0u32.to_le_bytes());
    }

    for &(base, blocks) in free_extents {
        buf.extend_from_slice(&base.to_le_bytes());
        buf.extend_from_slice(&blocks.to_le_bytes());
    }

    buf.resize(total, 0);

    virtio_adapter::with_global_disk(|device| {
        let mut lba = TEST_CATALOG_LBA;
        let mut pos = 0usize;
        while pos < buf.len() {
            device.write_block(lba, &buf[pos..pos + block_size])?;
            lba += 1;
            pos += block_size;
        }
        device.flush()
    })
    .expect("write_raw_catalog failed");
}

/// Writes `raw_on_disk` blocks directly to disk starting at `base_lba` and
/// returns the corresponding blob plaintext.
pub(super) fn write_raw_blob_blocks(
    base_lba: u64,
    raw_on_disk: &[u8],
    block_size: usize,
) -> Vec<u8> {
    assert_eq!(raw_on_disk.len() % block_size, 0);
    virtio_adapter::with_global_disk(|device| {
        let mut pos = 0usize;
        let mut lba = base_lba;
        while pos < raw_on_disk.len() {
            device.write_block(lba, &raw_on_disk[pos..pos + block_size])?;
            pos += block_size;
            lba += 1;
        }
        device.flush()
    })
    .expect("write_raw_blob_blocks failed");

    raw_on_disk.to_vec()
}

/// Fills remaining free space on a 4 KiB-block disk using 64-block chunks
/// followed by 1-block allocations until `NoSpace`. Returns the list of
/// `(BlobId, PersistedBlobMapping, payload)` written.
pub(super) fn fill_disk_to_nospace(
    block_size: u32,
    tag_start: u64,
) -> Vec<(BlobId, PersistedBlobMapping, Vec<u8>)> {
    let bs = block_size as usize;
    let mut written = Vec::new();
    let mut tag = tag_start;

    // Coarse fill with 64-block blobs to stay well within the 128-block catalog capacity.
    let big_len = 64 * bs;
    loop {
        let id = test_blob_id(tag);
        let payload = alloc::vec![(tag as u8).wrapping_mul(17).wrapping_add(1); big_len];
        match object_store::persist_blob_data_if_disk(id, &payload, false) {
            Ok(true) => {
                let mapping = object_store::lookup_mapping(&id)
                    .expect("lookup failed")
                    .expect("mapping missing after write");
                written.push((id, mapping, payload));
                tag += 1;
            }
            Err(ExofsError::NoSpace) => break,
            other => panic!("unexpected result during coarse fill: {:?}", other),
        }
    }

    // Fine fill 1 block at a time right up to heap_end_lba.
    loop {
        let id = test_blob_id(tag);
        let mut payload = alloc::vec![(tag as u8).wrapping_mul(31).wrapping_add(3); bs];
        payload[..8].copy_from_slice(&tag.to_le_bytes());
        match object_store::persist_blob_data_if_disk(id, &payload, false) {
            Ok(true) => {
                let mapping = object_store::lookup_mapping(&id)
                    .expect("lookup failed")
                    .expect("mapping missing after write");
                written.push((id, mapping, payload));
                tag += 1;
            }
            Err(ExofsError::NoSpace) => break,
            other => panic!("unexpected result during fine fill: {:?}", other),
        }
    }

    written
}
