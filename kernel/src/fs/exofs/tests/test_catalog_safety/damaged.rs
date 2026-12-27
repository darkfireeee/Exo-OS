//! A catalog that cannot be read, or that lies.

use super::super::support::{as_version, spoil_entries, FailMode};
use crate::fs::exofs::core::{BlobId, ExofsError};
use crate::fs::exofs::recovery::boot_recovery::boot_recovery_sequence;
use crate::fs::exofs::syscall::epoch_commit::commit_current_epoch;
use crate::fs::exofs::syscall::object_store::{
    self, zero_pending_marker_for_lba, PersistedBlobMapping,
};
use super::support::{
    BLOCKS_16_MIB_4K, BLOCK_SIZE_4K, HEAP_END_LBA_4K, SB_END_LBA_4K, SLOT_C_LBA_4K,
    TEST_CATALOG_BLOCKS, TEST_CATALOG_COPY_B_LBA, TEST_CATALOG_LBA, read_raw_block, reset_ram_state,
    setup_disk, simulate_reboot, teardown, test_blob_id, write_raw_block, write_raw_catalog,
};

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
