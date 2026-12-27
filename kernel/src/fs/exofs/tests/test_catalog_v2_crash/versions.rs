//! The old format becomes the new one, and never by halves.

use alloc::collections::BTreeMap;
use alloc::vec;
use alloc::vec::Vec;

use super::super::support::OrderedOp;
use crate::fs::exofs::core::{BlobId, ExofsError};
use crate::fs::exofs::recovery::boot_recovery::boot_recovery_sequence;
use crate::fs::exofs::syscall::epoch_commit::current_epoch;
use crate::fs::exofs::syscall::object_store::{
    self, zero_pending_marker_for_lba, PersistedBlobMapping, OBJECT_STORE,
};
use super::support::{
    BLOCKS_16_MIB_4K, BLOCKS_2_MIB_4K, BS_4K, BS_4K_USIZE, COPY_A_LBA, COPY_BLOCKS_NORMAL,
    COPY_BLOCKS_SMALL, COPY_B_LBA_NORMAL, COPY_B_LBA_SMALL, DISK_SIZE_16_MIB, HEAP_END_16_MIB,
    SLOT_C_LBA_16_MIB, assert_store_accounting, make_payload, read_raw_block, reset_ram_state,
    run_crash_matrix, setup_disk, simulate_reboot, teardown, test_blob_id, verify_copy_is_valid_v2,
    verify_untouched_files, write_raw_blocks, write_raw_v1_catalog, write_superblock_and_epoch,
    write_v2_copy,
};

// ─────────────────────────────────────────────────────────────────────────────
// Tests 11–13: v1 conversion, v1 conversion with pending zeros, virgin disk
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn test_v1_conversion_crash_matrix() {
    let dev = setup_disk(BS_4K, BLOCKS_16_MIB_4K);
    write_superblock_and_epoch(DISK_SIZE_16_MIB, 3);

    // Build a legacy v1 disk with 10 files (Copy B stays all zero).
    let mut mappings = Vec::new();
    let mut expected = BTreeMap::new();
    let mut lba = 2048u64;
    for i in 0..10u64 {
        let id = test_blob_id(1100 + i);
        let data = make_payload(1100 + i, 1, 1);
        write_raw_blocks(lba, &data, BS_4K_USIZE);
        mappings.push((
            id,
            PersistedBlobMapping { checksum: 0,
                base_lba: lba,
                allocated_blocks: 1,
                size_bytes: BS_4K_USIZE as u64,
                block_size: BS_4K,
            },
        ));
        expected.insert(id, data);
        lba += 1;
    }
    write_raw_v1_catalog(&mappings, &[], lba, BS_4K_USIZE);
    let initial_disk = dev.snapshot_storage();

    // Mount legacy v1 disk.
    simulate_reboot();
    assert_eq!(current_epoch(), 3);
    assert_store_accounting(HEAP_END_16_MIB, true);
    let (_, _, _, copy_a_outdated) = object_store::test_catalog_state();
    assert!(copy_a_outdated, "legacy v1 boot must set copy_a_outdated=true");

    // First write triggers v1 -> v2 conversion (B, flush, A, flush).
    let new_id = test_blob_id(1199);
    let new_data = make_payload(1199, 1, 1);
    dev.clear_ordered_log();
    assert!(object_store::persist_blob_data_if_disk(new_id, &new_data, false).expect("convert"));
    let ops = dev.take_ordered_log();

    // After conversion, both Copy B and Copy A must be valid v2 copies.
    let gen_b = verify_copy_is_valid_v2(COPY_B_LBA_NORMAL, 1);
    let gen_a = verify_copy_is_valid_v2(COPY_A_LBA, 2);
    assert!(gen_a > gen_b);
    let (_, _, _, copy_a_outdated_after) = object_store::test_catalog_state();
    assert!(!copy_a_outdated_after);

    run_crash_matrix(&dev, &initial_disk, &ops, BS_4K_USIZE, |model| {
        assert_eq!(current_epoch(), 3, "{model}: epoch lost during v1 conversion");
        assert_store_accounting(HEAP_END_16_MIB, true);
        verify_untouched_files(&expected, None, model);
        match object_store::load_blob_data_if_available(&new_id).expect("load new") {
            None => {}
            Some(got) => assert_eq!(got, new_data, "{model}: converted new file corrupted"),
        }
    });

    teardown();
}

#[test]
fn test_v1_conversion_pending_zeros() {
    let dev = setup_disk(BS_4K, BLOCKS_16_MIB_4K);

    // Part A: Legacy v1 disk WITH a zero-pending marker in slot C (resumed at boot).
    let keep_id = test_blob_id(1201);
    let keep_data = make_payload(1201, 1, 1);
    write_raw_blocks(2048, &keep_data, BS_4K_USIZE);
    write_raw_blocks(SLOT_C_LBA_16_MIB, &vec![0xBBu8; BS_4K_USIZE], BS_4K_USIZE);

    let marker_id = zero_pending_marker_for_lba(SLOT_C_LBA_16_MIB);
    write_raw_v1_catalog(
        &[
            (
                keep_id,
                PersistedBlobMapping { checksum: 0,
                    base_lba: 2048,
                    allocated_blocks: 1,
                    size_bytes: BS_4K_USIZE as u64,
                    block_size: BS_4K,
                },
            ),
            (
                marker_id,
                PersistedBlobMapping { checksum: 0,
                    base_lba: SLOT_C_LBA_16_MIB,
                    allocated_blocks: 1,
                    size_bytes: 0,
                    block_size: BS_4K,
                },
            ),
        ],
        &[(2049, HEAP_END_16_MIB - 2049)],
        BLOCKS_16_MIB_4K as u64,
        BS_4K_USIZE,
    );
    let disk_with_marker = dev.snapshot_storage();

    dev.clear_ordered_log();
    simulate_reboot();
    let boot_ops = dev.take_ordered_log();
    assert!(read_raw_block(SLOT_C_LBA_16_MIB).iter().all(|&b| b == 0));
    verify_copy_is_valid_v2(COPY_B_LBA_NORMAL, 1);
    verify_copy_is_valid_v2(COPY_A_LBA, 2);

    run_crash_matrix(&dev, &disk_with_marker, &boot_ops, BS_4K_USIZE, |model| {
        assert_store_accounting(HEAP_END_16_MIB, true);
        let got = object_store::load_blob_data_if_available(&keep_id)
            .expect("load keep")
            .unwrap_or_else(|| panic!("{model}: keep_id lost during boot resume"));
        assert_eq!(got, keep_data);
        assert!(
            read_raw_block(SLOT_C_LBA_16_MIB).iter().all(|&b| b == 0),
            "{model}: slot C must be zeroed after boot_recovery_sequence"
        );
    });

    // Part B: Legacy v1 disk with a reserved-zone file, relocated during conversion.
    // No zero may be written to slot C before Copy A is written & flushed.
    let dev = setup_disk(BS_4K, BLOCKS_16_MIB_4K);
    let legacy_id = test_blob_id(1202);
    let legacy_old = make_payload(1202, 1, 1);
    let legacy_new = make_payload(1202, 1, 2);
    write_raw_blocks(SLOT_C_LBA_16_MIB, &legacy_old, BS_4K_USIZE);
    write_raw_v1_catalog(
        &[(
            legacy_id,
            PersistedBlobMapping { checksum: 0,
                base_lba: SLOT_C_LBA_16_MIB,
                allocated_blocks: 1,
                size_bytes: BS_4K_USIZE as u64,
                block_size: BS_4K,
            },
        )],
        &[(2048, HEAP_END_16_MIB - 2048)],
        BLOCKS_16_MIB_4K as u64,
        BS_4K_USIZE,
    );
    let disk_part_b = dev.snapshot_storage();

    simulate_reboot();
    dev.clear_ordered_log();
    assert!(object_store::persist_blob_data_if_disk(legacy_id, &legacy_new, false).expect("reloc"));
    let reloc_ops = dev.take_ordered_log();

    let copy_a_write_pos = reloc_ops
        .iter()
        .position(|op| matches!(op, OrderedOp::Write(lba, _) if *lba == COPY_A_LBA))
        .expect("Copy A write missing");
    let first_zero_pos = reloc_ops
        .iter()
        .position(|op| matches!(op, OrderedOp::Write(lba, _) if *lba == SLOT_C_LBA_16_MIB))
        .expect("zero-fill write missing");
    assert!(
        first_zero_pos > copy_a_write_pos,
        "reserved zero-fill ({first_zero_pos}) happened before Copy A conversion ({copy_a_write_pos})"
    );

    run_crash_matrix(&dev, &disk_part_b, &reloc_ops, BS_4K_USIZE, |model| {
        assert_store_accounting(HEAP_END_16_MIB, true);
        let got = object_store::load_blob_data_if_available(&legacy_id)
            .expect("load legacy")
            .unwrap_or_else(|| panic!("{model}: legacy file lost"));
        assert!(got == legacy_old || got == legacy_new);
    });

    teardown();
}

#[test]
fn test_v2_reference_bytes() {
    // Exact mirror of `tools/exofs_mkroot/src/main.rs::test_mkroot_catalog_v2_reference_bytes`.
    let mappings = [
        (
            BlobId([0x11; 32]),
            PersistedBlobMapping { checksum: 0,
                base_lba: 2048,
                allocated_blocks: 1,
                size_bytes: 123,
                block_size: BS_4K,
            },
        ),
        (
            BlobId([0x22; 32]),
            PersistedBlobMapping { checksum: 0,
                base_lba: 2049,
                allocated_blocks: 2,
                size_bytes: 5000,
                block_size: BS_4K,
            },
        ),
        (
            BlobId([0x33; 32]),
            PersistedBlobMapping { checksum: 0,
                base_lba: 2051,
                allocated_blocks: 3,
                size_bytes: 12288,
                block_size: BS_4K,
            },
        ),
    ];
    let next_lba = 2054u64;
    let generation = 7u64;
    let payload_len = 72usize + 3 * 64;
    assert_eq!(payload_len, 264);

    let buf = object_store::test_serialize_catalog_v2(
        &mappings,
        &[],
        next_lba,
        BS_4K_USIZE,
        generation,
        COPY_BLOCKS_NORMAL,
    )
    .expect("test_serialize_catalog_v2 failed");

    let mut expected_header_prefix = [0u8; 40];
    expected_header_prefix[0..4].copy_from_slice(&0x4558_4F49u32.to_le_bytes());
    expected_header_prefix[4..6].copy_from_slice(&2u16.to_le_bytes());
    expected_header_prefix[6..8].copy_from_slice(&0u16.to_le_bytes());
    expected_header_prefix[8..16].copy_from_slice(&generation.to_le_bytes());
    expected_header_prefix[16..20].copy_from_slice(&3u32.to_le_bytes());
    expected_header_prefix[20..24].copy_from_slice(&0u32.to_le_bytes());
    expected_header_prefix[24..32].copy_from_slice(&next_lba.to_le_bytes());
    expected_header_prefix[32..40].copy_from_slice(&(payload_len as u64).to_le_bytes());
    assert_eq!(&buf[0..40], &expected_header_prefix);

    // Same hardcoded golden BLAKE3 digest as `exofs-mkroot`.
    const EXPECTED_CHECKSUM: [u8; 32] = [
        0xdd, 0xdb, 0x9f, 0xf6, 0x43, 0x92, 0x2c, 0x34, 0x7a, 0xe1, 0x06, 0x11, 0xea, 0x3b, 0xb8,
        0xec, 0x85, 0xc2, 0x87, 0x19, 0xae, 0x15, 0xc9, 0x6c, 0x02, 0xc0, 0xca, 0x73, 0x48, 0x2a,
        0xa8, 0x6e,
    ];
    assert_eq!(&buf[40..72], &EXPECTED_CHECKSUM);

    for (idx, (id, m)) in mappings.iter().enumerate() {
        let off = 72 + idx * 64;
        assert_eq!(&buf[off..off + 32], id.as_bytes());
        assert_eq!(&buf[off + 32..off + 40], &m.base_lba.to_le_bytes());
        assert_eq!(&buf[off + 40..off + 48], &m.allocated_blocks.to_le_bytes());
        assert_eq!(&buf[off + 48..off + 56], &m.size_bytes.to_le_bytes());
        assert_eq!(&buf[off + 56..off + 60], &BS_4K.to_le_bytes());
        assert_eq!(&buf[off + 60..off + 64], &0u32.to_le_bytes());
    }
    assert!(buf[payload_len..].iter().all(|&b| b == 0));

    // Roundtrip: write Copy B (gen 1) and Copy A (gen 2) as exofs-mkroot does, boot, verify.
    let _dev = setup_disk(BS_4K, BLOCKS_16_MIB_4K);
    write_v2_copy(COPY_B_LBA_NORMAL, COPY_BLOCKS_NORMAL, &mappings, &[], next_lba, 1, BS_4K_USIZE);
    write_v2_copy(COPY_A_LBA, COPY_BLOCKS_NORMAL, &mappings, &[], next_lba, 2, BS_4K_USIZE);
    simulate_reboot();
    for (id, m) in &mappings {
        assert_eq!(object_store::lookup_mapping(id).expect("lookup"), Some(*m));
    }
    assert_store_accounting(HEAP_END_16_MIB, true);

    teardown();
}

#[test]
fn test_v1_small_volume_too_big() {
    // 2 MiB small volume (heap_end_lba = 510 <= 769 -> copies are 64 blocks = 262,144 B).
    // Build a v1 catalog with 4,100 entries (32 + 4100*64 = 262,432 B > 64 blocks, fits in 128).
    let dev = setup_disk(BS_4K, BLOCKS_2_MIB_4K);
    let mut mappings = Vec::with_capacity(4_100);
    for i in 0..4_100u64 {
        mappings.push((
            test_blob_id(31_000 + i),
            PersistedBlobMapping { checksum: 0,
                base_lba: 192,
                allocated_blocks: 0,
                size_bytes: 0,
                block_size: BS_4K,
            },
        ));
    }
    write_raw_v1_catalog(&mappings, &[], 192, BS_4K_USIZE);

    // Mount must succeed (reads full 128-block v1 catalog and records v1_raw_len).
    simulate_reboot();
    assert!(object_store::lookup_mapping(&mappings[0].0).expect("lookup").is_some());
    assert!(object_store::lookup_mapping(&mappings[4_099].0).expect("lookup").is_some());

    // Delete 100 entries in RAM so the current snapshot IS smaller than 64 blocks —
    // conversion must STILL refuse with NoSpace because on-disk v1 exceeds 64 blocks!
    for i in 0..100usize {
        assert!(OBJECT_STORE.free_lba(&mappings[i].0).expect("free_lba").is_some());
    }

    let before = dev.snapshot_storage();
    dev.clear_ordered_log();
    assert_eq!(
        object_store::persist_catalog_to_global_disk(),
        Err(ExofsError::NoSpace)
    );
    assert_eq!(dev.snapshot_storage(), before, "disk must stay intact on NoSpace");
    assert!(dev.take_ordered_log().is_empty(), "no write/flush allowed on NoSpace");

    teardown();
}

#[test]
fn test_v1_damaged_copy_b_zero_refused() {
    // Copy A has a damaged v1 catalog (magic, version, or impossible counts) and
    // Copy B is all zero -> mount must be refused with zero disk writes.
    let id = test_blob_id(3201);
    let map = PersistedBlobMapping { checksum: 0,
        base_lba: 2048,
        allocated_blocks: 1,
        size_bytes: BS_4K as u64,
        block_size: BS_4K,
    };

    // Case 1: Bad magic in Copy A.
    let dev = setup_disk(BS_4K, BLOCKS_16_MIB_4K);
    write_raw_v1_catalog(&[(id, map)], &[], 2049, BS_4K_USIZE);
    let mut hdr = read_raw_block(COPY_A_LBA);
    hdr[0] ^= 0xFF;
    write_raw_blocks(COPY_A_LBA, &hdr, BS_4K_USIZE);
    let before = dev.snapshot_storage();
    dev.clear_ordered_log();
    reset_ram_state();
    assert_eq!(boot_recovery_sequence(), Err(ExofsError::InvalidMagic));
    assert_eq!(dev.snapshot_storage(), before);
    assert!(dev.take_ordered_log().is_empty());

    // Case 2: Unknown version with valid magic in Copy A.
    let dev = setup_disk(BS_4K, BLOCKS_16_MIB_4K);
    write_raw_v1_catalog(&[(id, map)], &[], 2049, BS_4K_USIZE);
    let mut hdr = read_raw_block(COPY_A_LBA);
    hdr[4..6].copy_from_slice(&77u16.to_le_bytes());
    write_raw_blocks(COPY_A_LBA, &hdr, BS_4K_USIZE);
    let before = dev.snapshot_storage();
    dev.clear_ordered_log();
    reset_ram_state();
    assert_eq!(
        boot_recovery_sequence(),
        Err(ExofsError::IncompatibleVersion)
    );
    assert_eq!(dev.snapshot_storage(), before);
    assert!(dev.take_ordered_log().is_empty());

    // Case 3: Impossible mapping count in Copy A.
    let dev = setup_disk(BS_4K, BLOCKS_16_MIB_4K);
    write_raw_v1_catalog(&[(id, map)], &[], 2049, BS_4K_USIZE);
    let mut hdr = read_raw_block(COPY_A_LBA);
    hdr[16..20].copy_from_slice(&50_000u32.to_le_bytes());
    write_raw_blocks(COPY_A_LBA, &hdr, BS_4K_USIZE);
    let before = dev.snapshot_storage();
    dev.clear_ordered_log();
    reset_ram_state();
    assert_eq!(
        boot_recovery_sequence(),
        Err(ExofsError::CorruptedStructure)
    );
    assert_eq!(dev.snapshot_storage(), before);
    assert!(dev.take_ordered_log().is_empty());

    teardown();
}

#[test]
fn test_entry_overlaps_catalog_zone_refused() {
    let bad_id = test_blob_id(3301);

    // All 4 combinations on normal volume (Copy A: 64..192, Copy B: 192..320):
    // (1) file on Copy A, (2) file on Copy B, (3) free extent on Copy A, (4) free extent on Copy B.
    let cases_normal: [(&str, Vec<(BlobId, PersistedBlobMapping)>, Vec<(u64, u64)>); 4] = [
        (
            "mapping_on_copy_a",
            vec![(
                bad_id,
                PersistedBlobMapping { checksum: 0,
                    base_lba: COPY_A_LBA + 10,
                    allocated_blocks: 2,
                    size_bytes: BS_4K as u64,
                    block_size: BS_4K,
                },
            )],
            vec![],
        ),
        (
            "mapping_on_copy_b",
            vec![(
                bad_id,
                PersistedBlobMapping { checksum: 0,
                    base_lba: COPY_B_LBA_NORMAL + 5,
                    allocated_blocks: 2,
                    size_bytes: BS_4K as u64,
                    block_size: BS_4K,
                },
            )],
            vec![],
        ),
        ("free_extent_on_copy_a", vec![], vec![(COPY_A_LBA + 1, 4)]),
        (
            "free_extent_on_copy_b",
            vec![],
            vec![(COPY_B_LBA_NORMAL, 4)],
        ),
    ];

    for (label, mappings, frees) in cases_normal {
        let dev = setup_disk(BS_4K, BLOCKS_16_MIB_4K);
        write_v2_copy(COPY_B_LBA_NORMAL, COPY_BLOCKS_NORMAL, &mappings, &frees, 2048, 1, BS_4K_USIZE);
        write_v2_copy(COPY_A_LBA, COPY_BLOCKS_NORMAL, &mappings, &frees, 2048, 2, BS_4K_USIZE);

        let before = dev.snapshot_storage();
        dev.clear_ordered_log();
        reset_ram_state();
        assert_eq!(
            boot_recovery_sequence(),
            Err(ExofsError::CorruptedStructure),
            "case {label} must be refused"
        );
        assert_eq!(dev.snapshot_storage(), before, "case {label}: disk modified");
        assert!(dev.take_ordered_log().is_empty(), "case {label}: unexpected I/O");
    }

    // Also verify small volume (Copy A: 64..128, Copy B: 128..192).
    let dev = setup_disk(BS_4K, BLOCKS_2_MIB_4K);
    write_v2_copy(
        COPY_B_LBA_SMALL,
        COPY_BLOCKS_SMALL,
        &[],
        &[(COPY_B_LBA_SMALL + 2, 1)],
        192,
        1,
        BS_4K_USIZE,
    );
    write_v2_copy(
        COPY_A_LBA,
        COPY_BLOCKS_SMALL,
        &[],
        &[(COPY_B_LBA_SMALL + 2, 1)],
        192,
        2,
        BS_4K_USIZE,
    );
    let before = dev.snapshot_storage();
    dev.clear_ordered_log();
    reset_ram_state();
    assert_eq!(
        boot_recovery_sequence(),
        Err(ExofsError::CorruptedStructure),
        "small volume free extent on Copy B must be refused"
    );
    assert_eq!(dev.snapshot_storage(), before);
    assert!(dev.take_ordered_log().is_empty());

    teardown();
}
