//! Which of the two copies is read, and what happens when one is damaged.

use alloc::vec;

use super::super::support::{as_version, spoil_entries, FailMode};
use crate::fs::exofs::core::ExofsError;
use crate::fs::exofs::recovery::boot_recovery::boot_recovery_sequence;
use crate::fs::exofs::syscall::object_store::{self, PersistedBlobMapping};
use super::support::{
    BLOCKS_16_MIB_4K, BS_4K, BS_4K_USIZE, COPY_A_LBA, COPY_BLOCKS_NORMAL, COPY_B_LBA_NORMAL,
    HEAP_END_16_MIB, assert_store_accounting, make_payload, read_raw_block, reset_ram_state,
    setup_disk, simulate_reboot, teardown, test_blob_id, write_raw_blocks, write_v2_copy,
};

// ─────────────────────────────────────────────────────────────────────────────
// Tests 14–19: Copy selection & refusal matrix
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn test_copy_selection_a_newer() {
    let _dev = setup_disk(BS_4K, BLOCKS_16_MIB_4K);
    let id_a = test_blob_id(1401);
    let id_b = test_blob_id(1402);
    let data_a = make_payload(1401, 1, 1);
    let data_b = make_payload(1402, 1, 1);
    write_raw_blocks(2048, &data_a, BS_4K_USIZE);
    write_raw_blocks(2049, &data_b, BS_4K_USIZE);

    let map_a = PersistedBlobMapping { checksum: 0,
        base_lba: 2048,
        allocated_blocks: 1,
        size_bytes: BS_4K_USIZE as u64,
        block_size: BS_4K,
    };
    let map_b = PersistedBlobMapping { checksum: 0,
        base_lba: 2049,
        allocated_blocks: 1,
        size_bytes: BS_4K_USIZE as u64,
        block_size: BS_4K,
    };

    write_v2_copy(COPY_A_LBA, COPY_BLOCKS_NORMAL, &[(id_a, map_a)], &[], 2049, 5, BS_4K_USIZE);
    write_v2_copy(
        COPY_B_LBA_NORMAL,
        COPY_BLOCKS_NORMAL,
        &[(id_b, map_b)],
        &[(2048, 1)],
        2050,
        4,
        BS_4K_USIZE,
    );

    simulate_reboot();
    assert_eq!(
        object_store::load_blob_data_if_available(&id_a).expect("load a"),
        Some(data_a)
    );
    assert_eq!(
        object_store::lookup_mapping(&id_b).expect("lookup b"),
        None
    );
    let (durable, _, next_gen, copy_a_outdated) = object_store::test_catalog_state();
    assert_eq!(durable, Some((true, 5)));
    assert_eq!(next_gen, 6);
    assert!(!copy_a_outdated);
    assert_store_accounting(HEAP_END_16_MIB, true);

    teardown();
}

#[test]
fn test_copy_selection_b_newer() {
    let _dev = setup_disk(BS_4K, BLOCKS_16_MIB_4K);
    let id_a = test_blob_id(1501);
    let id_b = test_blob_id(1502);
    let data_a = make_payload(1501, 1, 1);
    let data_b = make_payload(1502, 1, 1);
    write_raw_blocks(2048, &data_a, BS_4K_USIZE);
    write_raw_blocks(2049, &data_b, BS_4K_USIZE);

    let map_a = PersistedBlobMapping { checksum: 0,
        base_lba: 2048,
        allocated_blocks: 1,
        size_bytes: BS_4K_USIZE as u64,
        block_size: BS_4K,
    };
    let map_b = PersistedBlobMapping { checksum: 0,
        base_lba: 2049,
        allocated_blocks: 1,
        size_bytes: BS_4K_USIZE as u64,
        block_size: BS_4K,
    };

    write_v2_copy(COPY_A_LBA, COPY_BLOCKS_NORMAL, &[(id_a, map_a)], &[], 2049, 4, BS_4K_USIZE);
    write_v2_copy(
        COPY_B_LBA_NORMAL,
        COPY_BLOCKS_NORMAL,
        &[(id_b, map_b)],
        &[(2048, 1)],
        2050,
        5,
        BS_4K_USIZE,
    );

    simulate_reboot();
    assert_eq!(
        object_store::load_blob_data_if_available(&id_b).expect("load b"),
        Some(data_b)
    );
    assert_eq!(
        object_store::lookup_mapping(&id_a).expect("lookup a"),
        None
    );
    let (durable, _, next_gen, copy_a_outdated) = object_store::test_catalog_state();
    assert_eq!(durable, Some((false, 5)));
    assert_eq!(next_gen, 6);
    assert!(!copy_a_outdated);
    assert_store_accounting(HEAP_END_16_MIB, true);

    teardown();
}

#[test]
fn test_copy_newest_damaged() {
    let _dev = setup_disk(BS_4K, BLOCKS_16_MIB_4K);
    let id_a = test_blob_id(1601);
    let id_b = test_blob_id(1602);
    let data_a = make_payload(1601, 1, 1);
    let data_b = make_payload(1602, 1, 1);
    write_raw_blocks(2048, &data_a, BS_4K_USIZE);
    write_raw_blocks(2049, &data_b, BS_4K_USIZE);

    let map_a = PersistedBlobMapping { checksum: 0,
        base_lba: 2048,
        allocated_blocks: 1,
        size_bytes: BS_4K_USIZE as u64,
        block_size: BS_4K,
    };
    let map_b = PersistedBlobMapping { checksum: 0,
        base_lba: 2049,
        allocated_blocks: 1,
        size_bytes: BS_4K_USIZE as u64,
        block_size: BS_4K,
    };

    // Case 1: B is newer (gen 5) but checksum-damaged -> fall back to A (gen 4).
    write_v2_copy(COPY_A_LBA, COPY_BLOCKS_NORMAL, &[(id_a, map_a)], &[], 2049, 4, BS_4K_USIZE);
    write_v2_copy(
        COPY_B_LBA_NORMAL,
        COPY_BLOCKS_NORMAL,
        &[(id_b, map_b)],
        &[(2048, 1)],
        2050,
        5,
        BS_4K_USIZE,
    );
    let mut bad_b = read_raw_block(COPY_B_LBA_NORMAL);
    bad_b[40] ^= 0xFF;
    write_raw_blocks(COPY_B_LBA_NORMAL, &bad_b, BS_4K_USIZE);

    simulate_reboot();
    assert_eq!(
        object_store::load_blob_data_if_available(&id_a).expect("load a"),
        Some(data_a.clone())
    );
    assert_eq!(object_store::test_catalog_state().0, Some((true, 4)));

    // Case 2: A is newer (gen 5) but payload-damaged -> fall back to B (gen 4).
    write_v2_copy(COPY_A_LBA, COPY_BLOCKS_NORMAL, &[(id_a, map_a)], &[], 2049, 5, BS_4K_USIZE);
    write_v2_copy(
        COPY_B_LBA_NORMAL,
        COPY_BLOCKS_NORMAL,
        &[(id_b, map_b)],
        &[(2048, 1)],
        2050,
        4,
        BS_4K_USIZE,
    );
    let mut bad_a = read_raw_block(COPY_A_LBA);
    bad_a[80] ^= 0x01;
    write_raw_blocks(COPY_A_LBA, &bad_a, BS_4K_USIZE);

    simulate_reboot();
    assert_eq!(
        object_store::load_blob_data_if_available(&id_b).expect("load b"),
        Some(data_b)
    );
    assert_eq!(object_store::test_catalog_state().0, Some((false, 4)));

    teardown();
}

#[test]
fn test_copy_both_damaged_refuse() {
    let dev = setup_disk(BS_4K, BLOCKS_16_MIB_4K);
    boot_recovery_sequence().expect("virgin boot");
    let id = test_blob_id(1701);
    assert!(object_store::persist_blob_data_if_disk(id, &make_payload(1701, 1, 1), true)
        .expect("persist"));

    for lba in [COPY_A_LBA, COPY_B_LBA_NORMAL] {
        let mut blk = read_raw_block(lba);
        blk[45] ^= 0x55;
        spoil_entries(&mut blk);
        write_raw_blocks(lba, &blk, BS_4K_USIZE);
    }

    let before = dev.snapshot_storage();
    dev.clear_ordered_log();
    reset_ram_state();
    assert_eq!(boot_recovery_sequence(), Err(ExofsError::ChecksumMismatch));
    assert_eq!(dev.snapshot_storage(), before);
    assert!(dev.take_ordered_log().is_empty());

    teardown();
}

#[test]
fn test_copy_unknown_version_refuse() {
    let dev = setup_disk(BS_4K, BLOCKS_16_MIB_4K);
    boot_recovery_sequence().expect("virgin boot");
    let id = test_blob_id(1801);
    assert!(object_store::persist_blob_data_if_disk(id, &make_payload(1801, 1, 1), true)
        .expect("persist"));

    let good_disk = dev.snapshot_storage();

    // Sub-case 1: Copy A valid v2, Copy B has EXOI magic + version 3 -> refused.
    let mut hdr_b = read_raw_block(COPY_B_LBA_NORMAL);
    as_version(&mut hdr_b, 3);
    write_raw_blocks(COPY_B_LBA_NORMAL, &hdr_b, BS_4K_USIZE);
    let snap = dev.snapshot_storage();
    dev.clear_ordered_log();
    reset_ram_state();
    assert_eq!(
        boot_recovery_sequence(),
        Err(ExofsError::IncompatibleVersion)
    );
    assert_eq!(dev.snapshot_storage(), snap);
    assert!(dev.take_ordered_log().is_empty());

    // Sub-case 2: Copy A valid v2, Copy B has EXOI magic + version 1 -> refused.
    dev.restore_storage(&good_disk);
    let mut hdr_b1 = read_raw_block(COPY_B_LBA_NORMAL);
    as_version(&mut hdr_b1, 1);
    write_raw_blocks(COPY_B_LBA_NORMAL, &hdr_b1, BS_4K_USIZE);
    reset_ram_state();
    assert_eq!(
        boot_recovery_sequence(),
        Err(ExofsError::IncompatibleVersion)
    );

    // Sub-case 3: Copy B valid v2, Copy A has EXOI magic + version 99 -> refused.
    dev.restore_storage(&good_disk);
    let mut hdr_a = read_raw_block(COPY_A_LBA);
    as_version(&mut hdr_a, 99);
    write_raw_blocks(COPY_A_LBA, &hdr_a, BS_4K_USIZE);
    reset_ram_state();
    assert_eq!(
        boot_recovery_sequence(),
        Err(ExofsError::IncompatibleVersion)
    );

    // Sub-case 4 (§10.3): Copy B has non-EXOI garbage + version bytes 99 -> NOT unknown version;
    // Copy A valid v2 still mounts cleanly!
    dev.restore_storage(&good_disk);
    let mut garbage_b = vec![0xDEu8; BS_4K_USIZE];
    garbage_b[4..6].copy_from_slice(&99u16.to_le_bytes());
    write_raw_blocks(COPY_B_LBA_NORMAL, &garbage_b, BS_4K_USIZE);
    simulate_reboot();
    assert!(object_store::lookup_mapping(&id).expect("lookup").is_some());

    teardown();
}

#[test]
fn test_copy_read_error_refuse() {
    let dev = setup_disk(BS_4K, BLOCKS_16_MIB_4K);
    boot_recovery_sequence().expect("virgin boot");
    let id = test_blob_id(1901);
    assert!(object_store::persist_blob_data_if_disk(id, &make_payload(1901, 1, 1), true)
        .expect("persist"));
    let before = dev.snapshot_storage();

    // Fail read on Copy A only.
    dev.inject_failure(COPY_A_LBA, 1, FailMode::FailRead);
    dev.clear_ordered_log();
    reset_ram_state();
    assert_eq!(boot_recovery_sequence(), Err(ExofsError::IoError));
    assert_eq!(dev.snapshot_storage(), before);
    assert!(dev.take_ordered_log().is_empty());
    dev.clear_failures();

    // Fail read on Copy B only.
    dev.inject_failure(COPY_B_LBA_NORMAL, 1, FailMode::FailRead);
    dev.clear_ordered_log();
    reset_ram_state();
    assert_eq!(boot_recovery_sequence(), Err(ExofsError::IoError));
    assert_eq!(dev.snapshot_storage(), before);
    assert!(dev.take_ordered_log().is_empty());
    dev.clear_failures();

    teardown();
}
