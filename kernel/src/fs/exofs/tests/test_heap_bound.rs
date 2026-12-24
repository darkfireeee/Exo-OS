//! test_heap_bound.rs — ExoFS heap upper-bound and reserved-zone protection tests.
//!
//! Covers all 7 kernel test families (10 test functions) required by the plan:
//! - 1a/1b: Fill disk to NoSpace in 4 KiB and 512 B blocks, exact boundary accepted
//! - 2: Fill, free space in the middle, 3 commits, reboot -> data & all metadata intact
//! - 3: Existing slot C and final superblock survive filling the disk
//! - 4: Commit on a full disk fails cleanly with NoSpace and recovers after delete
//! - 5: Free extent overflowing past heap_end_lba is clamped to valid portion
//! - 6: Legacy blob in reserved zone stays intact across commits/reboot, relocates on rewrite
//! - 7a/7b/7c: Forged EpochRecord / ExoSuperblockDisk (epoch u64::MAX) inside a reserved
//!   blob (including legacy epoch root cleanup) never poisons recovery or commits

extern crate alloc;

use alloc::sync::Arc;
use alloc::vec::Vec;

use super::support::{install_mock_disk, reset_state, MockBlockDevice};
use crate::fs::exofs::cache::blob_cache::BLOB_CACHE;
use crate::fs::exofs::core::{
    BlobId, DiskOffset, EpochFlags, EpochId, ExofsError, ExofsResult, ObjectId,
};
use crate::fs::exofs::crypto::at_rest;
use crate::fs::exofs::epoch::epoch_barriers::register_nvme_flush_fn;
use crate::fs::exofs::epoch::epoch_record::EpochRecord;
use crate::fs::exofs::recovery::boot_recovery::boot_recovery_sequence;
use crate::fs::exofs::storage::superblock::ExoSuperblockDisk;
use crate::fs::exofs::storage::superblock_backup::{self, MirrorIndex, MirrorReadResult, MirrorStatus};
use crate::fs::exofs::storage::{layout, virtio_adapter};
use crate::fs::exofs::syscall::epoch_commit::{
    self, commit_current_epoch, commit_in_progress, current_epoch, reset_epoch_counter,
};
use crate::fs::exofs::syscall::object_fd::OBJECT_TABLE;
use crate::fs::exofs::syscall::object_store::{self, PersistedBlobMapping, OBJECT_STORE};

const BLOCK_SIZE_512: u32 = 512;
const BLOCKS_16_MIB_512: usize = 32_768;
const BLOCK_SIZE_4K: u32 = 4096;
const BLOCKS_16_MIB_4K: usize = 4_096;
const DISK_SIZE_16_MIB: u64 = 16 * 1024 * 1024;
const HEAP_END_LBA_4K: u64 = 4_094;
const HEAP_END_LBA_512: u64 = 32_752;

const TEST_CATALOG_LBA: u64 = 64;
const TEST_CATALOG_BLOCKS: usize = 128;
const TEST_CATALOG_MAGIC: u32 = 0x4558_4F49;
const TEST_CATALOG_VERSION: u16 = 1;
const TEST_CATALOG_HEADER_SIZE: usize = 32;
const TEST_CATALOG_ENTRY_SIZE: usize = 64;
const TEST_CATALOG_FREE_ENTRY_SIZE: usize = 16;

fn setup_disk(block_size: u32, blocks: usize) -> Arc<MockBlockDevice> {
    reset_state();
    reset_epoch_counter();
    let dev = install_mock_disk(block_size, blocks);
    register_nvme_flush_fn(virtio_adapter::flush_global_disk);
    dev
}

fn teardown() {
    reset_state();
    reset_epoch_counter();
}

fn simulate_reboot() {
    BLOB_CACHE.flush_all_force();
    OBJECT_TABLE.reset_all();
    OBJECT_STORE.reset_all();
    reset_epoch_counter();
    boot_recovery_sequence().expect("boot_recovery_sequence failed on reboot");
}

fn test_blob_id(tag: u64) -> BlobId {
    let mut seed = [0u8; 16];
    seed[..8].copy_from_slice(b"HB_TEST_");
    seed[8..16].copy_from_slice(&tag.to_le_bytes());
    BlobId::from_bytes_blake3(&seed)
}

fn read_slot_record(offset: DiskOffset) -> Option<EpochRecord> {
    let data = virtio_adapter::read_at_offset(offset, 104).ok()?;
    if data.len() != 104 {
        return None;
    }
    let mut buf = [0u8; 104];
    buf.copy_from_slice(&data);
    EpochRecord::from_bytes(&buf).ok().flatten()
}

fn write_slot_record(offset: DiskOffset, epoch_id: u64) {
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

fn write_superblock_with_uuid_and_epoch(disk_size: u64, uuid: [u8; 16], epoch_current: u64) {
    let mut sb = ExoSuperblockDisk::new_volume(disk_size, b"exofs-hb", uuid, 1);
    sb.epoch_current = epoch_current;
    sb.finalize();
    let write_fn = |data: &[u8], offset: DiskOffset| -> ExofsResult<usize> {
        virtio_adapter::write_at_offset(offset, data)
    };
    superblock_backup::write_superblock_mirrors(&sb, disk_size, false, &write_fn)
        .expect("write_superblock_mirrors failed");
}

fn read_all_sb_mirrors(disk_size: u64, skip_mirror_end: bool) -> [MirrorReadResult; 3] {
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
fn write_raw_catalog(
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
/// returns the corresponding blob plaintext (pre-XORed with `at_rest::xor_block`
/// when at-rest encryption is active under `cfg(test)`).
fn write_raw_blob_blocks_and_compute_plaintext(
    blob_id: &BlobId,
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

    let mut plaintext = raw_on_disk.to_vec();
    if let Some(key) = at_rest::blob_at_rest_key(blob_id) {
        let mut off = 0usize;
        while off < plaintext.len() {
            at_rest::xor_block(
                &key,
                blob_id,
                off as u64,
                &mut plaintext[off..off + block_size],
            );
            off += block_size;
        }
    }
    plaintext
}

/// Fills remaining free space on a 4 KiB-block disk using 64-block chunks
/// followed by 1-block allocations until `NoSpace`. Returns the list of
/// `(BlobId, PersistedBlobMapping, payload)` written.
fn fill_disk_to_nospace(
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

// ─────────────────────────────────────────────────────────────────────────────
// Family 1: Fill to NoSpace (4 KiB and 512 B blocks) + exact boundary accepted
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn heap_bound_fill_to_nospace_4k() {
    let _dev = setup_disk(BLOCK_SIZE_4K, BLOCKS_16_MIB_4K);

    let written = fill_disk_to_nospace(BLOCK_SIZE_4K, 1);
    assert!(!written.is_empty(), "expected at least one blob written");

    let mut max_end = 0u64;
    for (_, mapping, _) in &written {
        let end = mapping.base_lba + mapping.allocated_blocks;
        assert!(
            end <= HEAP_END_LBA_4K,
            "blob exceeded 4K heap_end_lba: end={} > {}",
            end,
            HEAP_END_LBA_4K
        );
        if end > max_end {
            max_end = end;
        }
    }
    assert_eq!(
        max_end, HEAP_END_LBA_4K,
        "a file ending exactly at heap_end_lba ({}) must be accepted",
        HEAP_END_LBA_4K
    );

    // One more 1-block allocation must fail with NoSpace.
    let overflow_id = test_blob_id(999_999);
    let one_block = alloc::vec![0x77u8; BLOCK_SIZE_4K as usize];
    assert_eq!(
        object_store::persist_blob_data_if_disk(overflow_id, &one_block, false),
        Err(ExofsError::NoSpace)
    );
    assert!(object_store::lookup_mapping(&overflow_id)
        .expect("lookup failed")
        .is_none());

    // Disk too small to contain slot C (< 8 KiB) must return NoSpace without panic.
    let _tiny = setup_disk(BLOCK_SIZE_4K, 1);
    assert_eq!(
        object_store::persist_blob_data_if_disk(overflow_id, &one_block, false),
        Err(ExofsError::NoSpace)
    );

    teardown();
}

#[test]
fn heap_bound_fill_to_nospace_512() {
    let _dev = setup_disk(BLOCK_SIZE_512, BLOCKS_16_MIB_512);

    let written = fill_disk_to_nospace(BLOCK_SIZE_512, 10_000);
    assert!(!written.is_empty(), "expected at least one blob written");

    let mut max_end = 0u64;
    for (_, mapping, _) in &written {
        let end = mapping.base_lba + mapping.allocated_blocks;
        assert!(
            end <= HEAP_END_LBA_512,
            "blob exceeded 512B heap_end_lba: end={} > {}",
            end,
            HEAP_END_LBA_512
        );
        if end > max_end {
            max_end = end;
        }
    }
    assert_eq!(
        max_end, HEAP_END_LBA_512,
        "a file ending exactly at 512B heap_end_lba ({}) must be accepted",
        HEAP_END_LBA_512
    );

    let overflow_id = test_blob_id(888_888);
    let one_block = alloc::vec![0x33u8; BLOCK_SIZE_512 as usize];
    assert_eq!(
        object_store::persist_blob_data_if_disk(overflow_id, &one_block, false),
        Err(ExofsError::NoSpace)
    );

    teardown();
}

// ─────────────────────────────────────────────────────────────────────────────
// Family 2: Fill, free space in the middle, 3 commits, reboot
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn heap_bound_fill_free_commit_reboot() {
    let _dev = setup_disk(BLOCK_SIZE_4K, BLOCKS_16_MIB_4K);
    let uuid = [0x42u8; 16];
    write_superblock_with_uuid_and_epoch(DISK_SIZE_16_MIB, uuid, 1);

    let written = fill_disk_to_nospace(BLOCK_SIZE_4K, 100);
    let (last_id, last_mapping, last_payload) = written.last().expect("last blob").clone();
    assert_eq!(
        last_mapping.base_lba + last_mapping.allocated_blocks,
        HEAP_END_LBA_4K
    );

    // Free one 64-block blob in the middle so 3 commits have space for journal + root.
    let (mid_id, _, _) = &written[written.len() / 4];
    object_store::free_blob_mapping(mid_id).expect("free middle blob");

    assert_eq!(commit_current_epoch().expect("commit 1").new_epoch, 2);
    assert_eq!(commit_current_epoch().expect("commit 2").new_epoch, 3);
    assert_eq!(commit_current_epoch().expect("commit 3").new_epoch, 4);

    simulate_reboot();
    assert_eq!(current_epoch(), 4);

    // Last file (ending right at LBA 4094) must be byte-for-byte intact.
    let reloaded = object_store::load_blob_data_if_available(&last_id)
        .expect("load last blob")
        .expect("last blob present");
    assert_eq!(reloaded, last_payload);

    // Slot C must be valid with epoch 4.
    let slot_c = layout::epoch_slot_c(DISK_SIZE_16_MIB).expect("slot C offset");
    let rec_c = read_slot_record(slot_c).expect("slot C must be valid");
    assert_eq!(rec_c.epoch_id().0, 4);

    // All 3 superblock mirrors must be valid with epoch 4 and original UUID.
    let mirrors = read_all_sb_mirrors(DISK_SIZE_16_MIB, false);
    for m in &mirrors {
        assert_eq!(m.status, MirrorStatus::Valid, "mirror {:?} invalid", m.index);
        assert_eq!(m.data.epoch_current, 4);
        assert_eq!(m.data.uuid, uuid);
    }

    teardown();
}

// ─────────────────────────────────────────────────────────────────────────────
// Family 3: Existing slot C and final superblock survive filling the disk
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn heap_bound_reserved_zones_survive_fill() {
    let _dev = setup_disk(BLOCK_SIZE_4K, BLOCKS_16_MIB_4K);
    let uuid = [0x7Au8; 16];
    let slot_c = layout::epoch_slot_c(DISK_SIZE_16_MIB).expect("slot C offset");

    write_superblock_with_uuid_and_epoch(DISK_SIZE_16_MIB, uuid, 7);
    write_slot_record(slot_c, 7);

    // Confirm both are valid before filling.
    assert_eq!(
        read_slot_record(slot_c).expect("slot C before fill").epoch_id().0,
        7
    );
    let mirrors_before = read_all_sb_mirrors(DISK_SIZE_16_MIB, false);
    assert_eq!(mirrors_before[2].status, MirrorStatus::Valid);

    // Fill disk until NoSpace.
    let written = fill_disk_to_nospace(BLOCK_SIZE_4K, 500);
    assert!(!written.is_empty());

    // Both slot C and final superblock copy must remain valid and intact.
    let rec_c = read_slot_record(slot_c).expect("slot C destroyed by fill");
    assert_eq!(rec_c.epoch_id().0, 7);

    let mirrors_after = read_all_sb_mirrors(DISK_SIZE_16_MIB, false);
    assert_eq!(
        mirrors_after[2].status,
        MirrorStatus::Valid,
        "final superblock mirror destroyed by fill"
    );
    assert_eq!(mirrors_after[2].data.epoch_current, 7);
    assert_eq!(mirrors_after[2].data.uuid, uuid);

    teardown();
}

// ─────────────────────────────────────────────────────────────────────────────
// Family 4: Commit on a full disk fails cleanly and recovers after delete
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn heap_bound_commit_on_full_disk() {
    let _dev = setup_disk(BLOCK_SIZE_4K, BLOCKS_16_MIB_4K);
    let uuid = [0x99u8; 16];
    write_superblock_with_uuid_and_epoch(DISK_SIZE_16_MIB, uuid, 1);

    // First commit succeeds -> epoch 2 in slot A and all 3 superblock mirrors.
    assert_eq!(commit_current_epoch().expect("initial commit").new_epoch, 2);
    assert_eq!(current_epoch(), 2);

    // Fill all remaining heap blocks up to HEAP_END_LBA_4K.
    let written = fill_disk_to_nospace(BLOCK_SIZE_4K, 1_000);
    assert!(!written.is_empty());

    // Commit on full disk must fail with NoSpace.
    let res = commit_current_epoch();
    assert_eq!(res.err(), Some(ExofsError::NoSpace));

    // Verify clean failure invariants (§2.4):
    assert_eq!(current_epoch(), 2, "epoch must not advance on failed commit");
    assert!(!commit_in_progress(), "commit_in_progress must be cleared");
    let rec_a = read_slot_record(layout::epoch_slot_a()).expect("slot A must remain valid");
    assert_eq!(rec_a.epoch_id().0, 2);
    let mirrors = read_all_sb_mirrors(DISK_SIZE_16_MIB, false);
    for m in &mirrors {
        assert_eq!(m.status, MirrorStatus::Valid);
        assert_eq!(m.data.epoch_current, 2);
        assert_eq!(m.data.uuid, uuid);
    }

    // Delete a blob to free space, then commit must succeed.
    let (victim_id, _, _) = &written[0];
    object_store::free_blob_mapping(victim_id).expect("free blob");

    let recovered = commit_current_epoch().expect("commit after freeing space must succeed");
    assert_eq!(recovered.new_epoch, 3);
    assert_eq!(current_epoch(), 3);
    assert!(!commit_in_progress());

    teardown();
}

// ─────────────────────────────────────────────────────────────────────────────
// Family 5: Free extent overflowing past heap_end_lba is clamped
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn heap_bound_free_extent_overflow() {
    let _dev = setup_disk(BLOCK_SIZE_4K, BLOCKS_16_MIB_4K);

    // Hand-craft a catalog where next_lba = 4096 (beyond heap_end_lba = 4094)
    // and a single free extent covers 4092..4096 (2 valid blocks + 2 reserved blocks).
    let filler_id = test_blob_id(2_000);
    let filler_mapping = PersistedBlobMapping { checksum: 0,
        base_lba: 2048,
        allocated_blocks: 4092 - 2048,
        size_bytes: (4092 - 2048) * BLOCK_SIZE_4K as u64,
        block_size: BLOCK_SIZE_4K,
    };
    write_raw_catalog(
        &[(filler_id, filler_mapping)],
        &[(4092, 4)],
        4096,
        BLOCK_SIZE_4K as usize,
    );

    // Mounting/loading this catalog with next_lba > heap_end_lba must succeed.
    boot_recovery_sequence().expect("boot_recovery_sequence must not fail");

    // Asking for 4 blocks must fail (cannot extend into 4094..4096).
    let big_id = test_blob_id(2_001);
    let four_blocks = alloc::vec![0xAAu8; 4 * BLOCK_SIZE_4K as usize];
    assert_eq!(
        object_store::persist_blob_data_if_disk(big_id, &four_blocks, true),
        Err(ExofsError::NoSpace)
    );

    // Asking for 2 blocks must succeed and use the valid clamped portion 4092..4094.
    let two_id = test_blob_id(2_002);
    let two_blocks = alloc::vec![0xBBu8; 2 * BLOCK_SIZE_4K as usize];
    assert!(object_store::persist_blob_data_if_disk(two_id, &two_blocks, true)
        .expect("2-block allocation in clamped extent must succeed"));
    let mapping = object_store::lookup_mapping(&two_id)
        .expect("lookup failed")
        .expect("mapping present");
    assert_eq!(mapping.base_lba, 4092);
    assert_eq!(mapping.allocated_blocks, 2);

    // No blocks remain under heap_end_lba.
    let extra_id = test_blob_id(2_003);
    let one_block = alloc::vec![0xCCu8; BLOCK_SIZE_4K as usize];
    assert_eq!(
        object_store::persist_blob_data_if_disk(extra_id, &one_block, true),
        Err(ExofsError::NoSpace)
    );

    teardown();
}

// ─────────────────────────────────────────────────────────────────────────────
// Family 6: Legacy blob occupying reserved zone (4094..4096)
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn heap_bound_legacy_blob_in_reserved_zone() {
    let _dev = setup_disk(BLOCK_SIZE_4K, BLOCKS_16_MIB_4K);
    let uuid = [0x66u8; 16];
    write_superblock_with_uuid_and_epoch(DISK_SIZE_16_MIB, uuid, 1);

    let legacy_id = test_blob_id(3_000);
    let mut raw_bytes = alloc::vec![0u8; 2 * BLOCK_SIZE_4K as usize];
    for (idx, b) in raw_bytes.iter_mut().enumerate() {
        *b = ((idx * 13 + 7) & 0xFF) as u8;
    }
    let original_plaintext = write_raw_blob_blocks_and_compute_plaintext(
        &legacy_id,
        HEAP_END_LBA_4K,
        &raw_bytes,
        BLOCK_SIZE_4K as usize,
    );
    let legacy_mapping = PersistedBlobMapping { checksum: 0,
        base_lba: HEAP_END_LBA_4K,
        allocated_blocks: 2,
        size_bytes: raw_bytes.len() as u64,
        block_size: BLOCK_SIZE_4K,
    };
    write_raw_catalog(
        &[(legacy_id, legacy_mapping)],
        &[(2048, HEAP_END_LBA_4K - 2048)],
        BLOCKS_16_MIB_4K as u64,
        BLOCK_SIZE_4K as usize,
    );

    simulate_reboot();
    assert_eq!(current_epoch(), 1);

    // 4 commits while legacy blob occupies 4094..4096 -> A/B alternate, mirror_end skipped.
    for expected_epoch in 2u64..=5 {
        let res = commit_current_epoch().expect("commit with occupied reserved zone");
        assert_eq!(res.new_epoch, expected_epoch);
    }

    simulate_reboot();
    assert_eq!(current_epoch(), 5);

    // Legacy file must remain byte-for-byte intact after 4 commits + reboot.
    let reloaded = object_store::load_blob_data_if_available(&legacy_id)
        .expect("load legacy blob")
        .expect("legacy blob present");
    assert_eq!(reloaded, original_plaintext);

    // Variant without space: fill the heap so no blocks exist below HEAP_END_LBA_4K,
    // then attempt a smaller rewrite (1 block <= 2 allocated blocks) -> must fail with
    // NoSpace rather than reusing in place, leaving original content intact.
    let fillers = fill_disk_to_nospace(BLOCK_SIZE_4K, 3_100);
    assert!(!fillers.is_empty());
    let small_update = alloc::vec![0x12u8; BLOCK_SIZE_4K as usize];
    assert_eq!(
        object_store::persist_blob_data_if_disk(legacy_id, &small_update, true),
        Err(ExofsError::NoSpace)
    );
    assert_eq!(
        object_store::lookup_mapping(&legacy_id)
            .expect("lookup failed")
            .expect("still mapped")
            .base_lba,
        HEAP_END_LBA_4K
    );
    let still_intact = object_store::load_blob_data_if_available(&legacy_id)
        .expect("load legacy after NoSpace")
        .expect("legacy blob still present");
    assert_eq!(still_intact, original_plaintext);

    // Free space and rewrite legacy blob -> must relocate below HEAP_END_LBA_4K and zero 4094..4096.
    object_store::free_blob_mapping(&fillers[0].0).expect("free filler");
    let relocated_data = alloc::vec![0x5Eu8; BLOCK_SIZE_4K as usize];
    assert!(object_store::persist_blob_data_if_disk(legacy_id, &relocated_data, true)
        .expect("rewrite legacy blob with space must succeed"));
    let new_mapping = object_store::lookup_mapping(&legacy_id)
        .expect("lookup failed")
        .expect("relocated mapping");
    assert!(
        new_mapping.base_lba + new_mapping.allocated_blocks <= HEAP_END_LBA_4K,
        "relocated blob still in reserved zone: {:?}",
        new_mapping
    );
    assert_eq!(
        object_store::load_blob_data_if_available(&legacy_id)
            .expect("load relocated")
            .expect("relocated data"),
        relocated_data
    );

    // Reserved blocks 4094..4096 must have been zeroed before catalog persistence.
    let zero_block = alloc::vec![0u8; BLOCK_SIZE_4K as usize];
    let slot_c_bytes = virtio_adapter::read_at_offset(
        layout::epoch_slot_c(DISK_SIZE_16_MIB).expect("slot C"),
        BLOCK_SIZE_4K as usize,
    )
    .expect("read slot C raw");
    let sb_end_bytes = virtio_adapter::read_at_offset(
        layout::superblock_mirror_end(DISK_SIZE_16_MIB).expect("sb end"),
        BLOCK_SIZE_4K as usize,
    )
    .expect("read sb end raw");
    assert_eq!(slot_c_bytes, zero_block);
    assert_eq!(sb_end_bytes, zero_block);

    // 3 subsequent commits without reboot must resume using slot C and final superblock mirror.
    for expected_epoch in 6u64..=8 {
        let res = commit_current_epoch().expect("commit after relocation");
        assert_eq!(res.new_epoch, expected_epoch);
    }

    let slot_c = layout::epoch_slot_c(DISK_SIZE_16_MIB).expect("slot C offset");
    let rec_c = read_slot_record(slot_c).expect("slot C must be valid again after 3 commits");
    assert!((6..=8).contains(&rec_c.epoch_id().0));

    let mirrors = read_all_sb_mirrors(DISK_SIZE_16_MIB, false);
    for m in &mirrors {
        assert_eq!(m.status, MirrorStatus::Valid, "mirror {:?} must be valid", m.index);
        assert_eq!(m.data.epoch_current, 8);
        assert_eq!(m.data.uuid, uuid);
    }

    teardown();
}

// ─────────────────────────────────────────────────────────────────────────────
// Family 7a: Fake EpochRecord(u64::MAX) inside a legacy blob on slot C
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn heap_bound_fake_epoch_in_reserved_blob() {
    let _dev = setup_disk(BLOCK_SIZE_4K, BLOCKS_16_MIB_4K);
    let orig_uuid = [0x11u8; 16];
    write_superblock_with_uuid_and_epoch(DISK_SIZE_16_MIB, orig_uuid, 1);

    // Build raw bytes on disk with a valid EpochRecord(u64::MAX) at block 0 (LBA 4094 = slot C).
    let fake_rec = EpochRecord::new(
        EpochId(u64::MAX),
        EpochFlags::COMMITTED,
        999_999,
        ObjectId([0xFE; 32]),
        DiskOffset(1024 * 1024),
        DiskOffset::ZERO,
    );
    let mut raw_on_disk = alloc::vec![0x55u8; 2 * BLOCK_SIZE_4K as usize];
    raw_on_disk[..104].copy_from_slice(&fake_rec.to_bytes());

    let legacy_id = test_blob_id(4_001);
    let expected_plaintext = write_raw_blob_blocks_and_compute_plaintext(
        &legacy_id,
        HEAP_END_LBA_4K,
        &raw_on_disk,
        BLOCK_SIZE_4K as usize,
    );
    let legacy_mapping = PersistedBlobMapping { checksum: 0,
        base_lba: HEAP_END_LBA_4K,
        allocated_blocks: 2,
        size_bytes: raw_on_disk.len() as u64,
        block_size: BLOCK_SIZE_4K,
    };
    write_raw_catalog(
        &[(legacy_id, legacy_mapping)],
        &[(2048, HEAP_END_LBA_4K - 2048)],
        BLOCKS_16_MIB_4K as u64,
        BLOCK_SIZE_4K as usize,
    );

    // Anti-trap self-check: confirm raw disk bytes at slot C parse as valid EpochRecord(u64::MAX).
    let slot_c = layout::epoch_slot_c(DISK_SIZE_16_MIB).expect("slot C offset");
    let raw_slot_c = read_slot_record(slot_c).expect("raw slot C must contain valid forged record");
    assert_eq!(raw_slot_c.epoch_id().0, u64::MAX);

    // Reboot: slot C is occupied by legacy_id, so recovery must ignore u64::MAX.
    simulate_reboot();
    assert_eq!(current_epoch(), 1);
    assert_eq!(
        object_store::load_blob_data_if_available(&legacy_id)
            .expect("load blob")
            .expect("blob present"),
        expected_plaintext
    );

    // 3 commits + reboot: epoch must come from slots A/B, primary SB UUID intact, commits work.
    assert_eq!(commit_current_epoch().expect("commit 1").new_epoch, 2);
    assert_eq!(commit_current_epoch().expect("commit 2").new_epoch, 3);
    assert_eq!(commit_current_epoch().expect("commit 3").new_epoch, 4);

    simulate_reboot();
    assert_eq!(current_epoch(), 4);
    let mirrors = read_all_sb_mirrors(DISK_SIZE_16_MIB, true);
    assert_eq!(mirrors[0].status, MirrorStatus::Valid);
    assert_eq!(mirrors[0].data.uuid, orig_uuid);
    assert_eq!(mirrors[0].data.epoch_current, 4);
    assert_eq!(commit_current_epoch().expect("commit 4").new_epoch, 5);

    // Delete the file and reboot immediately WITHOUT any commit:
    // free_blob_mapping zeroes and flushes 4094..4096 before writing the catalog.
    object_store::free_blob_mapping(&legacy_id).expect("delete legacy blob");
    simulate_reboot();
    assert_eq!(current_epoch(), 5);
    assert!(
        read_slot_record(slot_c).is_none(),
        "forged EpochRecord must have been zeroed on delete"
    );
    let primary_after = read_all_sb_mirrors(DISK_SIZE_16_MIB, false);
    assert_eq!(primary_after[0].status, MirrorStatus::Valid);
    assert_eq!(primary_after[0].data.uuid, orig_uuid);
    assert_eq!(commit_current_epoch().expect("commit after delete").new_epoch, 6);

    teardown();
}

// ─────────────────────────────────────────────────────────────────────────────
// Family 7b: Fake ExoSuperblockDisk(u64::MAX) inside a legacy blob on mirror_end
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn heap_bound_fake_superblock_in_reserved_blob() {
    let _dev = setup_disk(BLOCK_SIZE_4K, BLOCKS_16_MIB_4K);
    let orig_uuid = [0x22u8; 16];
    let fake_uuid = [0xEEu8; 16];
    write_superblock_with_uuid_and_epoch(DISK_SIZE_16_MIB, orig_uuid, 1);

    // Build a valid forged superblock with epoch_current = u64::MAX and fake_uuid.
    let mut fake_sb = ExoSuperblockDisk::new_volume(DISK_SIZE_16_MIB, b"forged-sb", fake_uuid, 1);
    fake_sb.epoch_current = u64::MAX;
    fake_sb.finalize();
    let fake_sb_bytes = fake_sb.as_bytes();

    // Place forged superblock at block 1 (LBA 4095 = superblock_mirror_end).
    let mut raw_on_disk = alloc::vec![0x66u8; 2 * BLOCK_SIZE_4K as usize];
    let bs = BLOCK_SIZE_4K as usize;
    raw_on_disk[bs..bs + fake_sb_bytes.len()].copy_from_slice(&fake_sb_bytes);

    let legacy_id = test_blob_id(4_002);
    let expected_plaintext = write_raw_blob_blocks_and_compute_plaintext(
        &legacy_id,
        HEAP_END_LBA_4K,
        &raw_on_disk,
        bs,
    );
    let legacy_mapping = PersistedBlobMapping { checksum: 0,
        base_lba: HEAP_END_LBA_4K,
        allocated_blocks: 2,
        size_bytes: raw_on_disk.len() as u64,
        block_size: BLOCK_SIZE_4K,
    };
    write_raw_catalog(
        &[(legacy_id, legacy_mapping)],
        &[(2048, HEAP_END_LBA_4K - 2048)],
        BLOCKS_16_MIB_4K as u64,
        bs,
    );

    // Anti-trap self-check: confirm raw disk bytes at mirror_end parse as valid forged SB.
    let read_fn = |offset: DiskOffset, buf: &mut [u8]| -> ExofsResult<usize> {
        let data = virtio_adapter::read_at_offset(offset, buf.len())?;
        buf.copy_from_slice(&data);
        Ok(data.len())
    };
    let sb_end_off = layout::superblock_mirror_end(DISK_SIZE_16_MIB).expect("sb end offset");
    let raw_mirror_end =
        superblock_backup::read_superblock_mirror(MirrorIndex::MirrorEnd, sb_end_off, &read_fn);
    assert_eq!(raw_mirror_end.status, MirrorStatus::Valid);
    assert_eq!(raw_mirror_end.data.epoch_current, u64::MAX);
    assert_eq!(raw_mirror_end.data.uuid, fake_uuid);

    // Reboot: mirror_end is occupied by legacy_id -> must be skipped.
    simulate_reboot();
    assert_eq!(current_epoch(), 1);
    assert_eq!(
        object_store::load_blob_data_if_available(&legacy_id)
            .expect("load blob")
            .expect("blob present"),
        expected_plaintext
    );

    // 3 commits + reboot: primary SB keeps orig_uuid, epoch comes from A/B + primary/12k SB.
    assert_eq!(commit_current_epoch().expect("commit 1").new_epoch, 2);
    assert_eq!(commit_current_epoch().expect("commit 2").new_epoch, 3);
    assert_eq!(commit_current_epoch().expect("commit 3").new_epoch, 4);

    simulate_reboot();
    assert_eq!(current_epoch(), 4);
    let mirrors = read_all_sb_mirrors(DISK_SIZE_16_MIB, true);
    assert_eq!(mirrors[0].status, MirrorStatus::Valid);
    assert_eq!(mirrors[0].data.uuid, orig_uuid);
    assert_eq!(mirrors[0].data.epoch_current, 4);
    assert_eq!(mirrors[1].status, MirrorStatus::Valid);
    assert_eq!(mirrors[1].data.uuid, orig_uuid);
    assert_eq!(mirrors[2].status, MirrorStatus::Skipped);
    assert_eq!(commit_current_epoch().expect("commit 4").new_epoch, 5);

    // Delete file and reboot immediately WITHOUT commit.
    object_store::free_blob_mapping(&legacy_id).expect("delete legacy blob");
    simulate_reboot();
    assert_eq!(current_epoch(), 5);

    let after_delete = read_all_sb_mirrors(DISK_SIZE_16_MIB, false);
    assert_eq!(after_delete[0].status, MirrorStatus::Valid);
    assert_eq!(after_delete[0].data.uuid, orig_uuid);
    assert_ne!(
        after_delete[2].status,
        MirrorStatus::Valid,
        "forged superblock must have been zeroed on delete"
    );
    assert_eq!(commit_current_epoch().expect("commit after delete").new_epoch, 6);

    teardown();
}

// ─────────────────────────────────────────────────────────────────────────────
// Family 7c: Legacy epoch root blob in reserved zone cleaned by boot sweep
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn heap_bound_cleanup_legacy_zeroes() {
    let _dev = setup_disk(BLOCK_SIZE_4K, BLOCKS_16_MIB_4K);
    let orig_uuid = [0x33u8; 16];
    let fake_uuid = [0xDDu8; 16];
    write_superblock_with_uuid_and_epoch(DISK_SIZE_16_MIB, orig_uuid, 5);

    // Write valid slots A = 4 (protects blob epoch 3) and B = 5 (protects blob epoch 4).
    // Epoch 1's root blob is therefore unprotected and eligible for cleanup_legacy_epoch_blobs.
    write_slot_record(layout::epoch_slot_a(), 4);
    write_slot_record(layout::epoch_slot_b(), 5);

    let fake_rec = EpochRecord::new(
        EpochId(u64::MAX),
        EpochFlags::COMMITTED,
        777_777,
        ObjectId([0xFA; 32]),
        DiskOffset(1024 * 1024),
        DiskOffset::ZERO,
    );
    let mut fake_sb = ExoSuperblockDisk::new_volume(DISK_SIZE_16_MIB, b"forged-7c", fake_uuid, 1);
    fake_sb.epoch_current = u64::MAX;
    fake_sb.finalize();
    let fake_sb_bytes = fake_sb.as_bytes();

    let bs = BLOCK_SIZE_4K as usize;
    let mut raw_on_disk = alloc::vec![0x77u8; 2 * bs];
    raw_on_disk[..104].copy_from_slice(&fake_rec.to_bytes());
    raw_on_disk[bs..bs + fake_sb_bytes.len()].copy_from_slice(&fake_sb_bytes);

    let stale_root_id = epoch_commit::epoch_root_blob_id(1);
    let _plaintext = write_raw_blob_blocks_and_compute_plaintext(
        &stale_root_id,
        HEAP_END_LBA_4K,
        &raw_on_disk,
        bs,
    );
    let stale_mapping = PersistedBlobMapping { checksum: 0,
        base_lba: HEAP_END_LBA_4K,
        allocated_blocks: 2,
        size_bytes: raw_on_disk.len() as u64,
        block_size: BLOCK_SIZE_4K,
    };
    write_raw_catalog(
        &[(stale_root_id, stale_mapping)],
        &[(2048, HEAP_END_LBA_4K - 2048)],
        BLOCKS_16_MIB_4K as u64,
        bs,
    );

    // Anti-trap self-check: confirm forged metadata parses directly from raw disk.
    let slot_c = layout::epoch_slot_c(DISK_SIZE_16_MIB).expect("slot C offset");
    assert_eq!(
        read_slot_record(slot_c).expect("raw forged slot C").epoch_id().0,
        u64::MAX
    );

    // Step 1: Reboot -> boot_recovery_sequence restores epoch 5 from A/B and runs
    // cleanup_legacy_epoch_blobs -> free_epoch_blob_pair(1) -> free_lba adds 4094..4096
    // to pending_zero_ranges.
    simulate_reboot();
    assert_eq!(current_epoch(), 5);
    assert!(OBJECT_STORE.lookup(&stale_root_id).is_none());
    assert!(
        OBJECT_STORE.is_reserved_zone_occupied(HEAP_END_LBA_4K, 2),
        "pending_zero_ranges must keep reserved zone marked occupied until flushed"
    );

    // Step 2: Persist catalog -> must zero & flush 4094..4096 before writing the catalog.
    assert!(object_store::persist_catalog_to_global_disk().expect("persist catalog"));
    assert!(
        !OBJECT_STORE.is_reserved_zone_occupied(HEAP_END_LBA_4K, 2),
        "reserved zone must be free after pending zeros are flushed"
    );

    // Step 3: Verify both reserved blocks are literally all zeros on disk.
    let expected_zeros = alloc::vec![0u8; bs];
    let slot_c_raw = virtio_adapter::read_at_offset(slot_c, bs).expect("read slot C raw");
    let sb_end_raw = virtio_adapter::read_at_offset(
        layout::superblock_mirror_end(DISK_SIZE_16_MIB).expect("sb end"),
        bs,
    )
    .expect("read sb end raw");
    assert_eq!(slot_c_raw, expected_zeros);
    assert_eq!(sb_end_raw, expected_zeros);

    // Step 4: Final reboot -> restored epoch comes from A/B (= 5), not u64::MAX,
    // primary SB UUID intact, and subsequent commits succeed.
    simulate_reboot();
    assert_eq!(current_epoch(), 5);
    let mirrors = read_all_sb_mirrors(DISK_SIZE_16_MIB, false);
    assert_eq!(mirrors[0].status, MirrorStatus::Valid);
    assert_eq!(mirrors[0].data.uuid, orig_uuid);
    assert_eq!(commit_current_epoch().expect("commit after cleanup").new_epoch, 6);

    teardown();
}
