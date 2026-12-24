//! test_catalog_safety.rs — ExoFS catalog load failure refusal and crash-safe
//! reserved-zone zero-fill tests (14 tests covering TASK.md §3 and PLAN.md §7/§9.D).

extern crate alloc;

use alloc::sync::Arc;
use alloc::vec::Vec;

use super::support::{as_version, install_mock_disk, reset_state, spoil_entries, DiskOp, FailMode, MockBlockDevice};
use crate::fs::exofs::cache::blob_cache::BLOB_CACHE;
use crate::fs::exofs::core::{
    BlobId, DiskOffset, EpochFlags, EpochId, ExofsError, ExofsResult, ObjectId,
};
use crate::fs::exofs::crypto::at_rest;
use crate::fs::exofs::epoch::epoch_barriers::register_nvme_flush_fn;
use crate::fs::exofs::epoch::epoch_record::EpochRecord;
use crate::fs::exofs::recovery::boot_recovery::boot_recovery_sequence;
use crate::fs::exofs::storage::superblock::ExoSuperblockDisk;
use crate::fs::exofs::storage::superblock_backup::{self, MirrorIndex, MirrorStatus};
use crate::fs::exofs::storage::{layout, virtio_adapter};
use crate::fs::exofs::syscall::epoch_commit::{
    commit_current_epoch, current_epoch, reset_epoch_counter,
};
use crate::fs::exofs::syscall::object_fd::OBJECT_TABLE;
use crate::fs::exofs::syscall::object_store::{
    self, zero_pending_marker_for_lba, PersistedBlobMapping, OBJECT_STORE,
};

const BLOCK_SIZE_4K: u32 = 4096;
const BLOCKS_16_MIB_4K: usize = 4_096;
const DISK_SIZE_16_MIB: u64 = 16 * 1024 * 1024;
const HEAP_END_LBA_4K: u64 = 4_094;
const SLOT_C_LBA_4K: u64 = 4_094;
const SB_END_LBA_4K: u64 = 4_095;

const TEST_CATALOG_LBA: u64 = 64;
const TEST_CATALOG_COPY_B_LBA: u64 = 192;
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

fn reset_ram_state() {
    BLOB_CACHE.flush_all_force();
    OBJECT_TABLE.reset_all();
    OBJECT_STORE.reset_all();
    reset_epoch_counter();
}

fn simulate_reboot() {
    reset_ram_state();
    boot_recovery_sequence().expect("boot_recovery_sequence failed on reboot");
}

fn test_blob_id(tag: u64) -> BlobId {
    let mut seed = [0u8; 16];
    seed[..8].copy_from_slice(b"CATSAFE_");
    seed[8..16].copy_from_slice(&tag.to_le_bytes());
    BlobId::from_bytes_blake3(&seed)
}

fn read_raw_block(lba: u64) -> Vec<u8> {
    virtio_adapter::with_global_disk(|device| {
        let mut buf = alloc::vec![0u8; device.block_size() as usize];
        device.read_block(lba, &mut buf)?;
        Ok(buf)
    })
    .expect("read_raw_block failed")
}

fn write_raw_block(lba: u64, data: &[u8]) {
    virtio_adapter::with_global_disk(|device| {
        device.write_block(lba, data)?;
        device.flush()
    })
    .expect("write_raw_block failed");
}

fn is_block_all_zero(lba: u64) -> bool {
    read_raw_block(lba).iter().all(|&b| b == 0)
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
    let mut sb = ExoSuperblockDisk::new_volume(disk_size, b"exofs-cs", uuid, 1);
    sb.epoch_current = epoch_current;
    sb.finalize();
    let write_fn = |data: &[u8], offset: DiskOffset| -> ExofsResult<usize> {
        virtio_adapter::write_at_offset(offset, data)
    };
    superblock_backup::write_superblock_mirrors(&sb, disk_size, false, &write_fn)
        .expect("write_superblock_mirrors failed");
}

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

// ─────────────────────────────────────────────────────────────────────────────
// Tests 1a, 1b, 1c: Corrupted catalog header (magic, version, truncated)
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn test_corrupted_catalog_magic() {
    let _dev = setup_disk(BLOCK_SIZE_4K, BLOCKS_16_MIB_4K);
    boot_recovery_sequence().expect("virgin boot failed");

    let id = test_blob_id(101);
    let payload = alloc::vec![0x41u8; BLOCK_SIZE_4K as usize];
    assert!(object_store::persist_blob_data_if_disk(id, &payload, true).expect("persist"));

    // Corrupt the first byte of the catalog magic in both copies so neither is valid.
    for lba in [TEST_CATALOG_LBA, TEST_CATALOG_COPY_B_LBA] {
        let mut header_block = read_raw_block(lba);
        header_block[0] ^= 0x01;
        spoil_entries(&mut header_block);
        write_raw_block(lba, &header_block);
    }

    reset_ram_state();
    assert_eq!(boot_recovery_sequence(), Err(ExofsError::InvalidMagic));

    teardown();
}

#[test]
fn test_corrupted_catalog_version() {
    let _dev = setup_disk(BLOCK_SIZE_4K, BLOCKS_16_MIB_4K);
    boot_recovery_sequence().expect("virgin boot failed");

    let id = test_blob_id(102);
    let payload = alloc::vec![0x42u8; BLOCK_SIZE_4K as usize];
    assert!(object_store::persist_blob_data_if_disk(id, &payload, true).expect("persist"));

    // Only the version is damaged, and the checksum says so: nothing is lost.
    for lba in [TEST_CATALOG_LBA, TEST_CATALOG_COPY_B_LBA] {
        let mut header_block = read_raw_block(lba);
        header_block[4..6].copy_from_slice(&99u16.to_le_bytes());
        write_raw_block(lba, &header_block);
    }
    reset_ram_state();
    assert_eq!(boot_recovery_sequence(), Ok(()));
    assert_eq!(object_store::load_blob_data_if_available(&id).expect("load"), Some(payload));

    // A catalog that another version of the system has written in both copies.
    for lba in [TEST_CATALOG_LBA, TEST_CATALOG_COPY_B_LBA] {
        let mut header_block = read_raw_block(lba);
        as_version(&mut header_block, 99);
        write_raw_block(lba, &header_block);
    }

    reset_ram_state();
    assert_eq!(
        boot_recovery_sequence(),
        Err(ExofsError::IncompatibleVersion)
    );

    teardown();
}

#[test]
fn test_truncated_catalog_structure() {
    let _dev = setup_disk(BLOCK_SIZE_4K, BLOCKS_16_MIB_4K);
    boot_recovery_sequence().expect("virgin boot failed");

    let id = test_blob_id(103);
    let payload = alloc::vec![0x43u8; BLOCK_SIZE_4K as usize];
    assert!(object_store::persist_blob_data_if_disk(id, &payload, true).expect("persist"));

    // Forge mapping_count (bytes 16..20) in both copies so needed > 128 blocks.
    for lba in [TEST_CATALOG_LBA, TEST_CATALOG_COPY_B_LBA] {
        let mut header_block = read_raw_block(lba);
        header_block[16..20].copy_from_slice(&100_000u32.to_le_bytes());
        spoil_entries(&mut header_block);
        write_raw_block(lba, &header_block);
    }

    reset_ram_state();
    assert_eq!(
        boot_recovery_sequence(),
        Err(ExofsError::CorruptedStructure)
    );

    teardown();
}

// ─────────────────────────────────────────────────────────────────────────────
// Test 2: Catalog read I/O error at boot
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn test_catalog_read_io_error() {
    let dev = setup_disk(BLOCK_SIZE_4K, BLOCKS_16_MIB_4K);
    dev.inject_failure(
        TEST_CATALOG_LBA,
        TEST_CATALOG_BLOCKS as u64,
        FailMode::FailRead,
    );

    assert_eq!(boot_recovery_sequence(), Err(ExofsError::IoError));

    dev.clear_failures();
    teardown();
}

// ─────────────────────────────────────────────────────────────────────────────
// Test 3: Virgin disk boot non-regression
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn test_virgin_disk_boot() {
    let _dev = setup_disk(BLOCK_SIZE_4K, BLOCKS_16_MIB_4K);
    assert_eq!(boot_recovery_sequence(), Ok(()));

    let id = test_blob_id(301);
    let payload = alloc::vec![0x5Au8; BLOCK_SIZE_4K as usize];
    assert!(object_store::persist_blob_data_if_disk(id, &payload, true).expect("persist"));
    assert!(object_store::lookup_mapping(&id)
        .expect("lookup")
        .is_some());

    simulate_reboot();
    let reloaded = object_store::load_blob_data_if_available(&id)
        .expect("reload")
        .expect("blob must survive reboot");
    assert_eq!(reloaded, payload);

    teardown();
}

// ─────────────────────────────────────────────────────────────────────────────
// Test 4: lookup_mapping / persisted_size after failed catalog load
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn test_lookup_after_failed_catalog() {
    let _dev = setup_disk(BLOCK_SIZE_4K, BLOCKS_16_MIB_4K);
    boot_recovery_sequence().expect("virgin boot failed");

    let id = test_blob_id(401);
    let payload = alloc::vec![0x44u8; BLOCK_SIZE_4K as usize];
    assert!(object_store::persist_blob_data_if_disk(id, &payload, true).expect("persist"));

    for lba in [TEST_CATALOG_LBA, TEST_CATALOG_COPY_B_LBA] {
        let mut header_block = read_raw_block(lba);
        header_block[0] ^= 0x01;
        spoil_entries(&mut header_block);
        write_raw_block(lba, &header_block);
    }

    reset_ram_state();
    assert_eq!(boot_recovery_sequence(), Err(ExofsError::InvalidMagic));
    assert_eq!(
        object_store::lookup_mapping(&id),
        Err(ExofsError::InvalidState)
    );
    assert_eq!(
        object_store::persisted_size(&id),
        Err(ExofsError::InvalidState)
    );

    teardown();
}

// ─────────────────────────────────────────────────────────────────────────────
// Tests 5a, 5b, 5c: Crash-safe reserved-zone zero-fill (D3, D2, two ranges)
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn test_d3_delete_crash_safe() {
    let dev = setup_disk(BLOCK_SIZE_4K, BLOCKS_16_MIB_4K);
    let bs = BLOCK_SIZE_4K as usize;

    let legacy_id = test_blob_id(501);
    let raw_on_disk = alloc::vec![0xA5u8; 2 * bs];
    let original_plaintext =
        write_raw_blob_blocks_and_compute_plaintext(&legacy_id, HEAP_END_LBA_4K, &raw_on_disk, bs);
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
    let initial_disk = dev.snapshot_storage();

    // Measure total I/O ops on an uninterrupted delete.
    simulate_reboot();
    dev.clear_op_log();
    assert!(object_store::free_blob_mapping(&legacy_id)
        .expect("uninterrupted delete")
        .is_some());
    let total_ops = dev.take_op_log().len();
    assert!(
        total_ops >= 6,
        "expected multi-phase delete sequence, got {} ops",
        total_ops
    );

    // Replay with a simulated power loss after every single write/flush.
    for n in 0..=total_ops {
        dev.clear_crash();
        dev.restore_storage(&initial_disk);
        simulate_reboot();

        dev.set_crash_after(n as u32);
        let res = object_store::free_blob_mapping(&legacy_id);
        if n < total_ops {
            assert!(res.is_err(), "n={n}: expected crash error");
        } else {
            assert!(res.is_ok(), "n={n}: expected delete to succeed");
        }
        dev.clear_crash();

        // Rule 2 before resume_pending_zeros: any non-zero reserved block must
        // be marked occupied as soon as the catalog is loaded.
        reset_ram_state();
        assert!(object_store::load_catalog_from_global_disk().expect("catalog load after crash"));
        for lba in SLOT_C_LBA_4K..=SB_END_LBA_4K {
            if !is_block_all_zero(lba) {
                assert!(
                    OBJECT_STORE.is_reserved_zone_occupied(lba, 1),
                    "n={n}: reserved block {lba} has stale data but is marked free"
                );
            }
        }

        // Full reboot (including resume_pending_zeros): verify Rules 1 and 2.
        simulate_reboot();
        match object_store::lookup_mapping(&legacy_id).expect("lookup after reboot") {
            Some(_) => {
                let got = object_store::load_blob_data_if_available(&legacy_id)
                    .expect("load after reboot")
                    .expect("blob data missing");
                assert_eq!(
                    got, original_plaintext,
                    "n={n}: file still listed after crash but content destroyed"
                );
                assert!(
                    object_store::is_slot_c_occupied(),
                    "n={n}: slot C must remain occupied while legacy file exists"
                );
                assert!(
                    object_store::is_sb_mirror_end_occupied(),
                    "n={n}: sb_mirror_end must remain occupied while legacy file exists"
                );
            }
            None => {
                assert!(
                    is_block_all_zero(SLOT_C_LBA_4K),
                    "n={n}: slot C must be zeroed once delete committed"
                );
                assert!(
                    is_block_all_zero(SB_END_LBA_4K),
                    "n={n}: sb_mirror_end must be zeroed once delete committed"
                );
                assert!(!object_store::is_slot_c_occupied());
                assert!(!object_store::is_sb_mirror_end_occupied());
            }
        }
    }

    teardown();
}

#[test]
fn test_d2_rewrite_crash_safe() {
    let dev = setup_disk(BLOCK_SIZE_4K, BLOCKS_16_MIB_4K);
    let bs = BLOCK_SIZE_4K as usize;

    let legacy_id = test_blob_id(502);
    let raw_on_disk = alloc::vec![0xB4u8; 2 * bs];
    let original_plaintext =
        write_raw_blob_blocks_and_compute_plaintext(&legacy_id, HEAP_END_LBA_4K, &raw_on_disk, bs);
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
    let initial_disk = dev.snapshot_storage();
    let new_data = alloc::vec![0x5Eu8; bs];

    // Verify exact disk operation order with sync = false on a legacy v1 disk:
    // data -> flush -> Copy B (Phase A + conversion) -> flush -> Copy A -> flush
    // -> zeros (Phase B) -> flush -> flush (post-snapshot C) -> Copy B (Phase C) -> flush.
    simulate_reboot();
    dev.clear_op_log();
    assert!(
        object_store::persist_blob_data_if_disk(legacy_id, &new_data, false)
            .expect("uninterrupted rewrite with sync=false")
    );
    let ops = dev.take_op_log();
    let relocated = object_store::lookup_mapping(&legacy_id)
        .expect("lookup relocated")
        .expect("relocated mapping missing");
    assert!(relocated.base_lba + relocated.allocated_blocks <= HEAP_END_LBA_4K);
    assert_eq!(
        ops,
        alloc::vec![
            DiskOp::Write(relocated.base_lba),
            DiskOp::Flush,
            DiskOp::Write(TEST_CATALOG_COPY_B_LBA),
            DiskOp::Flush,
            DiskOp::Write(TEST_CATALOG_LBA),
            DiskOp::Flush,
            DiskOp::Write(SLOT_C_LBA_4K),
            DiskOp::Write(SB_END_LBA_4K),
            DiskOp::Flush,
            DiskOp::Flush,
            DiskOp::Write(TEST_CATALOG_COPY_B_LBA),
            DiskOp::Flush,
        ],
        "unexpected disk op order during reserved-zone relocation with sync=false"
    );
    assert!(
        !object_store::is_slot_c_occupied(),
        "slot C must be free after uninterrupted rewrite"
    );

    let total_ops = ops.len();
    let phase_c_write_idx = 10usize;
    let phase_c_flush_idx = 11usize;

    // Replay with a simulated power loss after every single write/flush.
    for n in 0..=total_ops {
        dev.clear_crash();
        dev.restore_storage(&initial_disk);
        simulate_reboot();

        dev.set_crash_after(n as u32);
        let res = object_store::persist_blob_data_if_disk(legacy_id, &new_data, false);
        if n < total_ops {
            assert!(res.is_err(), "n={n}: expected crash error");
        } else {
            assert!(res.is_ok(), "n={n}: expected rewrite to succeed");
        }
        dev.clear_crash();

        // Phase C occupancy check: on failure during Phase C catalog write or
        // final flush, slot C must STILL report occupied; only after a full
        // successful persist does it report free.
        if n == phase_c_write_idx || n == phase_c_flush_idx {
            assert!(
                object_store::is_slot_c_occupied(),
                "n={n}: slot C must remain occupied after Phase C failure"
            );
        } else if n == total_ops {
            assert!(
                !object_store::is_slot_c_occupied(),
                "n={n}: slot C must be free after full persist"
            );
        }

        // Rule 2 before resume_pending_zeros.
        reset_ram_state();
        assert!(object_store::load_catalog_from_global_disk().expect("catalog load after crash"));
        for lba in SLOT_C_LBA_4K..=SB_END_LBA_4K {
            if !is_block_all_zero(lba) {
                assert!(
                    OBJECT_STORE.is_reserved_zone_occupied(lba, 1),
                    "n={n}: reserved block {lba} has stale data but is marked free"
                );
            }
        }

        // Full reboot: verify either old or new content is completely intact.
        simulate_reboot();
        let mapping = object_store::lookup_mapping(&legacy_id)
            .expect("lookup after reboot")
            .expect("rewritten blob must still exist");
        let got = object_store::load_blob_data_if_available(&legacy_id)
            .expect("load after reboot")
            .expect("blob payload missing");
        if mapping.base_lba >= HEAP_END_LBA_4K {
            assert_eq!(
                got, original_plaintext,
                "n={n}: old mapping kept after crash but original content destroyed"
            );
            assert!(object_store::is_slot_c_occupied());
        } else {
            assert_eq!(
                got, new_data,
                "n={n}: relocated mapping committed but new content corrupted"
            );
            assert!(is_block_all_zero(SLOT_C_LBA_4K));
            assert!(is_block_all_zero(SB_END_LBA_4K));
            assert!(!object_store::is_slot_c_occupied());
            assert!(!object_store::is_sb_mirror_end_occupied());
        }
    }

    // Explicit Phase C retry check without reboot: fail on Phase C catalog write,
    // verify slot C stays occupied, then succeed on retry and verify it becomes free.
    dev.clear_crash();
    dev.restore_storage(&initial_disk);
    simulate_reboot();
    dev.set_crash_after(phase_c_write_idx as u32);
    assert!(object_store::persist_blob_data_if_disk(legacy_id, &new_data, false).is_err());
    dev.clear_crash();
    assert!(
        object_store::is_slot_c_occupied(),
        "slot C must remain occupied when Phase C catalog write fails"
    );
    assert!(
        object_store::persist_catalog_to_global_disk()
            .expect("retry persist after Phase C failure must succeed")
    );
    assert!(
        !object_store::is_slot_c_occupied(),
        "slot C must become free after retry persist succeeds"
    );

    teardown();
}

#[test]
fn test_d3_two_ranges_crash_safe() {
    let dev = setup_disk(BLOCK_SIZE_4K, BLOCKS_16_MIB_4K);
    let bs = BLOCK_SIZE_4K as usize;

    let blob_c = test_blob_id(503);
    let blob_sb = test_blob_id(504);
    let raw_c = alloc::vec![0xC1u8; bs];
    let raw_sb = alloc::vec![0xD2u8; bs];
    let plain_c =
        write_raw_blob_blocks_and_compute_plaintext(&blob_c, SLOT_C_LBA_4K, &raw_c, bs);
    let plain_sb =
        write_raw_blob_blocks_and_compute_plaintext(&blob_sb, SB_END_LBA_4K, &raw_sb, bs);

    let map_c = PersistedBlobMapping { checksum: 0,
        base_lba: SLOT_C_LBA_4K,
        allocated_blocks: 1,
        size_bytes: bs as u64,
        block_size: BLOCK_SIZE_4K,
    };
    let map_sb = PersistedBlobMapping { checksum: 0,
        base_lba: SB_END_LBA_4K,
        allocated_blocks: 1,
        size_bytes: bs as u64,
        block_size: BLOCK_SIZE_4K,
    };
    write_raw_catalog(
        &[(blob_c, map_c), (blob_sb, map_sb)],
        &[(2048, HEAP_END_LBA_4K - 2048)],
        BLOCKS_16_MIB_4K as u64,
        bs,
    );
    let initial_disk = dev.snapshot_storage();

    // Measure total ops when both reserved-zone blobs are freed together.
    simulate_reboot();
    dev.clear_op_log();
    assert!(OBJECT_STORE.free_lba(&blob_c).expect("free_lba c").is_some());
    assert!(OBJECT_STORE
        .free_lba(&blob_sb)
        .expect("free_lba sb")
        .is_some());
    assert!(object_store::persist_catalog_to_global_disk().expect("uninterrupted persist"));
    let total_ops = dev.take_op_log().len();
    assert!(total_ops >= 6);

    for n in 0..=total_ops {
        dev.clear_crash();
        dev.restore_storage(&initial_disk);
        simulate_reboot();

        assert!(OBJECT_STORE.free_lba(&blob_c).expect("free_lba c").is_some());
        assert!(OBJECT_STORE
            .free_lba(&blob_sb)
            .expect("free_lba sb")
            .is_some());
        dev.set_crash_after(n as u32);
        let res = object_store::persist_catalog_to_global_disk();
        if n < total_ops {
            assert!(res.is_err(), "n={n}: expected crash error");
        } else {
            assert!(res.is_ok(), "n={n}: expected persist to succeed");
        }
        dev.clear_crash();

        // Both ranges must stay protected as long as their blocks are non-zero.
        reset_ram_state();
        assert!(object_store::load_catalog_from_global_disk().expect("catalog load after crash"));
        if !is_block_all_zero(SLOT_C_LBA_4K) {
            assert!(
                OBJECT_STORE.is_reserved_zone_occupied(SLOT_C_LBA_4K, 1),
                "n={n}: slot C non-zero but marked free"
            );
        }
        if !is_block_all_zero(SB_END_LBA_4K) {
            assert!(
                OBJECT_STORE.is_reserved_zone_occupied(SB_END_LBA_4K, 1),
                "n={n}: sb_mirror_end non-zero but marked free"
            );
        }

        simulate_reboot();
        let has_c = object_store::lookup_mapping(&blob_c)
            .expect("lookup c")
            .is_some();
        let has_sb = object_store::lookup_mapping(&blob_sb)
            .expect("lookup sb")
            .is_some();
        assert_eq!(
            has_c, has_sb,
            "n={n}: both blobs must commit or roll back together"
        );
        if has_c {
            assert_eq!(
                object_store::load_blob_data_if_available(&blob_c)
                    .expect("load c")
                    .expect("c present"),
                plain_c
            );
            assert_eq!(
                object_store::load_blob_data_if_available(&blob_sb)
                    .expect("load sb")
                    .expect("sb present"),
                plain_sb
            );
        } else {
            assert!(is_block_all_zero(SLOT_C_LBA_4K));
            assert!(is_block_all_zero(SB_END_LBA_4K));
            assert!(!object_store::is_slot_c_occupied());
            assert!(!object_store::is_sb_mirror_end_occupied());
        }
    }

    teardown();
}

// ─────────────────────────────────────────────────────────────────────────────
// Tests 6a, 6b: Forged EpochRecord / Superblock in reserved zone across crashes
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn test_forged_epoch_in_reserved_zone_slot_c() {
    let dev = setup_disk(BLOCK_SIZE_4K, BLOCKS_16_MIB_4K);
    let bs = BLOCK_SIZE_4K as usize;

    let orig_uuid = [0x19u8; 16];
    write_superblock_with_uuid_and_epoch(DISK_SIZE_16_MIB, orig_uuid, 1);
    write_slot_record(layout::epoch_slot_a(), 2);
    write_slot_record(layout::epoch_slot_b(), 3);

    let fake_rec = EpochRecord::new(
        EpochId(u64::MAX),
        EpochFlags::COMMITTED,
        999_999,
        ObjectId([0xFE; 32]),
        DiskOffset(1024 * 1024),
        DiskOffset::ZERO,
    );
    let mut raw_on_disk = alloc::vec![0x55u8; bs];
    raw_on_disk[..104].copy_from_slice(&fake_rec.to_bytes());

    let legacy_id = test_blob_id(601);
    let _plain =
        write_raw_blob_blocks_and_compute_plaintext(&legacy_id, SLOT_C_LBA_4K, &raw_on_disk, bs);
    let legacy_mapping = PersistedBlobMapping { checksum: 0,
        base_lba: SLOT_C_LBA_4K,
        allocated_blocks: 1,
        size_bytes: bs as u64,
        block_size: BLOCK_SIZE_4K,
    };
    write_raw_catalog(
        &[(legacy_id, legacy_mapping)],
        &[(2048, HEAP_END_LBA_4K - 2048)],
        BLOCKS_16_MIB_4K as u64,
        bs,
    );

    // Anti-trap self-check: raw bytes at slot C parse as valid EpochRecord(u64::MAX).
    let slot_c = layout::epoch_slot_c(DISK_SIZE_16_MIB).expect("slot C offset");
    assert_eq!(
        read_slot_record(slot_c)
            .expect("raw slot C must parse as forged EpochRecord")
            .epoch_id()
            .0,
        u64::MAX
    );

    let initial_disk = dev.snapshot_storage();
    simulate_reboot();
    assert_eq!(current_epoch(), 3);
    dev.clear_op_log();
    assert!(object_store::free_blob_mapping(&legacy_id)
        .expect("uninterrupted delete")
        .is_some());
    let total_ops = dev.take_op_log().len();

    for n in 0..=total_ops {
        dev.clear_crash();
        dev.restore_storage(&initial_disk);
        simulate_reboot();
        assert_eq!(current_epoch(), 3);

        dev.set_crash_after(n as u32);
        let res = object_store::free_blob_mapping(&legacy_id);
        if n < total_ops {
            assert!(res.is_err(), "n={n}: expected crash error");
        } else {
            assert!(res.is_ok(), "n={n}: expected delete to succeed");
        }
        dev.clear_crash();

        simulate_reboot();
        assert_eq!(
            current_epoch(),
            3,
            "n={n}: forged EpochRecord(u64::MAX) poisoned restored epoch"
        );
        assert_eq!(
            commit_current_epoch()
                .expect("commit after reboot")
                .new_epoch,
            4
        );
    }

    teardown();
}

#[test]
fn test_forged_superblock_in_reserved_zone_sb_end() {
    let dev = setup_disk(BLOCK_SIZE_4K, BLOCKS_16_MIB_4K);
    let bs = BLOCK_SIZE_4K as usize;

    let orig_uuid = [0x29u8; 16];
    let fake_uuid = [0xEEu8; 16];
    write_superblock_with_uuid_and_epoch(DISK_SIZE_16_MIB, orig_uuid, 3);

    let mut fake_sb = ExoSuperblockDisk::new_volume(DISK_SIZE_16_MIB, b"forged-sb", fake_uuid, 1);
    fake_sb.epoch_current = u64::MAX;
    fake_sb.finalize();
    let fake_sb_bytes = fake_sb.as_bytes();

    let mut raw_on_disk = alloc::vec![0x66u8; bs];
    raw_on_disk[..fake_sb_bytes.len()].copy_from_slice(&fake_sb_bytes);

    let legacy_id = test_blob_id(602);
    let _plain =
        write_raw_blob_blocks_and_compute_plaintext(&legacy_id, SB_END_LBA_4K, &raw_on_disk, bs);
    let legacy_mapping = PersistedBlobMapping { checksum: 0,
        base_lba: SB_END_LBA_4K,
        allocated_blocks: 1,
        size_bytes: bs as u64,
        block_size: BLOCK_SIZE_4K,
    };
    write_raw_catalog(
        &[(legacy_id, legacy_mapping)],
        &[(2048, HEAP_END_LBA_4K - 2048)],
        BLOCKS_16_MIB_4K as u64,
        bs,
    );

    // Anti-trap self-check: raw bytes at mirror_end parse as valid forged SB.
    let read_fn = |offset: DiskOffset, buf: &mut [u8]| -> ExofsResult<usize> {
        let data = virtio_adapter::read_at_offset(offset, buf.len())?;
        if data.len() != buf.len() {
            return Err(ExofsError::IoError);
        }
        buf.copy_from_slice(&data);
        Ok(data.len())
    };
    let sb_end_off = layout::superblock_mirror_end(DISK_SIZE_16_MIB).expect("sb end offset");
    let raw_mirror =
        superblock_backup::read_superblock_mirror(MirrorIndex::MirrorEnd, sb_end_off, &read_fn);
    assert_eq!(raw_mirror.status, MirrorStatus::Valid);
    assert_eq!(raw_mirror.data.epoch_current, u64::MAX);
    assert_eq!(raw_mirror.data.uuid, fake_uuid);

    let initial_disk = dev.snapshot_storage();
    simulate_reboot();
    assert_eq!(current_epoch(), 3);
    dev.clear_op_log();
    assert!(object_store::free_blob_mapping(&legacy_id)
        .expect("uninterrupted delete")
        .is_some());
    let total_ops = dev.take_op_log().len();

    for n in 0..=total_ops {
        dev.clear_crash();
        dev.restore_storage(&initial_disk);
        simulate_reboot();
        assert_eq!(current_epoch(), 3);

        dev.set_crash_after(n as u32);
        let res = object_store::free_blob_mapping(&legacy_id);
        if n < total_ops {
            assert!(res.is_err(), "n={n}: expected crash error");
        } else {
            assert!(res.is_ok(), "n={n}: expected delete to succeed");
        }
        dev.clear_crash();

        simulate_reboot();
        assert_eq!(
            current_epoch(),
            3,
            "n={n}: forged superblock poisoned restored epoch"
        );
        let skip_end = object_store::is_sb_mirror_end_occupied();
        let recovered =
            superblock_backup::recover_superblock(DISK_SIZE_16_MIB, skip_end, &read_fn)
                .expect("recover_superblock after reboot");
        assert_eq!(
            recovered.superblock.uuid, orig_uuid,
            "n={n}: forged superblock UUID leaked"
        );
        assert_eq!(recovered.superblock.epoch_current, 3);
    }

    teardown();
}

// ─────────────────────────────────────────────────────────────────────────────
// Test 7: Witness D0 — normal growing rewrite interrupted before catalog write
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn test_d0_witness_normal_rewrite() {
    let dev = setup_disk(BLOCK_SIZE_4K, BLOCKS_16_MIB_4K);
    let bs = BLOCK_SIZE_4K as usize;
    boot_recovery_sequence().expect("virgin boot failed");

    let id = test_blob_id(701);
    let old_data = alloc::vec![0x3Au8; bs];
    assert!(object_store::persist_blob_data_if_disk(id, &old_data, true).expect("initial write"));
    let old_mapping = object_store::lookup_mapping(&id)
        .expect("lookup")
        .expect("mapping present");
    assert!(old_mapping.base_lba + old_mapping.allocated_blocks <= HEAP_END_LBA_4K);

    // Cut power right before the catalog write when growing/relocating the file.
    dev.inject_failure(
        TEST_CATALOG_LBA,
        (TEST_CATALOG_BLOCKS * 2) as u64,
        FailMode::FailWrite,
    );
    let new_data = alloc::vec![0x7Bu8; 2 * bs];
    assert_eq!(
        object_store::persist_blob_data_if_disk(id, &new_data, true),
        Err(ExofsError::IoError)
    );

    dev.clear_failures();
    simulate_reboot();
    let reloaded = object_store::load_blob_data_if_available(&id)
        .expect("load after reboot")
        .expect("blob must still exist");
    assert_eq!(reloaded, old_data);

    teardown();
}

// ─────────────────────────────────────────────────────────────────────────────
// Test 8: No ExoFS write reaches the disk after a refused mount
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn test_ensure_no_writes_after_failed_mount() {
    let dev = setup_disk(BLOCK_SIZE_4K, BLOCKS_16_MIB_4K);
    let bs = BLOCK_SIZE_4K as usize;
    boot_recovery_sequence().expect("virgin boot failed");

    let id = test_blob_id(801);
    let payload = alloc::vec![0x88u8; bs];
    assert!(object_store::persist_blob_data_if_disk(id, &payload, true).expect("persist"));

    // Corrupt catalog magic in both copies and attempt boot.
    for lba in [TEST_CATALOG_LBA, TEST_CATALOG_COPY_B_LBA] {
        let mut header_block = read_raw_block(lba);
        header_block[0] ^= 0x01;
        spoil_entries(&mut header_block);
        write_raw_block(lba, &header_block);
    }

    reset_ram_state();
    assert_eq!(boot_recovery_sequence(), Err(ExofsError::InvalidMagic));

    let before = dev.snapshot_storage();
    dev.clear_op_log();

    let other_id = test_blob_id(802);
    assert_eq!(
        object_store::persist_blob_data_if_disk(other_id, &payload, true),
        Err(ExofsError::InvalidState)
    );
    assert_eq!(
        object_store::free_blob_mapping(&id),
        Err(ExofsError::InvalidState)
    );
    assert_eq!(
        object_store::persist_catalog_to_global_disk(),
        Err(ExofsError::InvalidState)
    );
    assert!(
        commit_current_epoch().is_err(),
        "commit_current_epoch must fail after refused mount"
    );

    let after = dev.snapshot_storage();
    assert_eq!(
        before, after,
        "disk image must be byte-for-byte identical after refused mount"
    );
    assert!(
        dev.take_op_log().is_empty(),
        "no write or flush may reach the disk after refused mount"
    );

    teardown();
}

// ─────────────────────────────────────────────────────────────────────────────
// Test 9: Invalid zero-pending markers refused with zero disk writes afterward
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn test_marker_out_of_zone_refused() {
    let bs = BLOCK_SIZE_4K as usize;
    let normal_id = test_blob_id(901);
    let write_id = test_blob_id(902);
    let normal_mapping = PersistedBlobMapping { checksum: 0,
        base_lba: 2048,
        allocated_blocks: 1,
        size_bytes: bs as u64,
        block_size: BLOCK_SIZE_4K,
    };
    let payload = alloc::vec![0x99u8; bs];

    let cases: [(&str, BlobId, PersistedBlobMapping); 3] = [
        (
            "superblock_lba_0",
            zero_pending_marker_for_lba(0),
            PersistedBlobMapping { checksum: 0,
                base_lba: 0,
                allocated_blocks: 1,
                size_bytes: 0,
                block_size: BLOCK_SIZE_4K,
            },
        ),
        (
            "catalog_lba_64",
            zero_pending_marker_for_lba(TEST_CATALOG_LBA),
            PersistedBlobMapping { checksum: 0,
                base_lba: TEST_CATALOG_LBA,
                allocated_blocks: 1,
                size_bytes: 0,
                block_size: BLOCK_SIZE_4K,
            },
        ),
        (
            "mismatched_base_lba",
            zero_pending_marker_for_lba(SB_END_LBA_4K),
            PersistedBlobMapping { checksum: 0,
                base_lba: SLOT_C_LBA_4K,
                allocated_blocks: 1,
                size_bytes: 0,
                block_size: BLOCK_SIZE_4K,
            },
        ),
    ];

    for (label, bad_marker_id, bad_marker_mapping) in cases {
        let dev = setup_disk(BLOCK_SIZE_4K, BLOCKS_16_MIB_4K);
        write_raw_catalog(
            &[(normal_id, normal_mapping), (bad_marker_id, bad_marker_mapping)],
            &[(2049, HEAP_END_LBA_4K - 2049)],
            2049,
            bs,
        );

        let before = dev.snapshot_storage();
        dev.clear_op_log();

        reset_ram_state();
        assert_eq!(
            boot_recovery_sequence(),
            Err(ExofsError::CorruptedStructure),
            "case {label}: invalid marker must be refused"
        );
        assert_eq!(
            object_store::persist_blob_data_if_disk(write_id, &payload, true),
            Err(ExofsError::InvalidState),
            "case {label}: write must be blocked after marker refusal"
        );
        assert_eq!(
            object_store::free_blob_mapping(&normal_id),
            Err(ExofsError::InvalidState),
            "case {label}: delete must be blocked after marker refusal"
        );

        assert_eq!(
            dev.snapshot_storage(),
            before,
            "case {label}: disk image must remain byte-for-byte identical after refusal"
        );
        assert!(
            dev.take_op_log().is_empty(),
            "case {label}: no write or flush may reach the disk after refusal"
        );

        teardown();
    }
}
