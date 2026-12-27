//! A full disk keeps its limits.

use crate::fs::exofs::core::ExofsError;
use crate::fs::exofs::recovery::boot_recovery::boot_recovery_sequence;
use crate::fs::exofs::storage::superblock_backup::MirrorStatus;
use crate::fs::exofs::storage::layout;
use crate::fs::exofs::syscall::epoch_commit::{
    commit_current_epoch, commit_in_progress, current_epoch,
};
use crate::fs::exofs::syscall::object_store::{self, PersistedBlobMapping};
use super::support::{
    BLOCKS_16_MIB_4K, BLOCKS_16_MIB_512, BLOCK_SIZE_4K, BLOCK_SIZE_512, DISK_SIZE_16_MIB,
    HEAP_END_LBA_4K, HEAP_END_LBA_512, fill_disk_to_nospace, read_all_sb_mirrors, read_slot_record,
    setup_disk, simulate_reboot, teardown, test_blob_id, write_raw_catalog, write_slot_record,
    write_superblock_with_uuid_and_epoch,
};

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
