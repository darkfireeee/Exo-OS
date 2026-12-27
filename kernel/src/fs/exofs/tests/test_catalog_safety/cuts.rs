//! The power goes during a removal or a new version.

use super::super::support::{DiskOp, FailMode};
use crate::fs::exofs::core::ExofsError;
use crate::fs::exofs::recovery::boot_recovery::boot_recovery_sequence;
use crate::fs::exofs::syscall::object_store::{self, PersistedBlobMapping, OBJECT_STORE};
use super::support::{
    BLOCKS_16_MIB_4K, BLOCK_SIZE_4K, HEAP_END_LBA_4K, SB_END_LBA_4K, SLOT_C_LBA_4K,
    TEST_CATALOG_BLOCKS, TEST_CATALOG_COPY_B_LBA, TEST_CATALOG_LBA, is_block_all_zero,
    reset_ram_state, setup_disk, simulate_reboot, teardown, test_blob_id, write_raw_blob_blocks,
    write_raw_catalog,
};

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
        write_raw_blob_blocks(HEAP_END_LBA_4K, &raw_on_disk, bs);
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
        write_raw_blob_blocks(HEAP_END_LBA_4K, &raw_on_disk, bs);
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
        write_raw_blob_blocks(SLOT_C_LBA_4K, &raw_c, bs);
    let plain_sb =
        write_raw_blob_blocks(SB_END_LBA_4K, &raw_sb, bs);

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
