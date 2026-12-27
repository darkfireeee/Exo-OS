//! Contents that an older version has put where nothing may be.

use crate::fs::exofs::core::{DiskOffset, EpochFlags, EpochId, ExofsError, ExofsResult, ObjectId};
use crate::fs::exofs::epoch::epoch_record::EpochRecord;
use crate::fs::exofs::storage::superblock::ExoSuperblockDisk;
use crate::fs::exofs::storage::superblock_backup::{self, MirrorIndex, MirrorStatus};
use crate::fs::exofs::storage::{layout, virtio_adapter};
use crate::fs::exofs::syscall::epoch_commit::{self, commit_current_epoch, current_epoch};
use crate::fs::exofs::syscall::object_store::{self, PersistedBlobMapping, OBJECT_STORE};
use super::support::{
    BLOCKS_16_MIB_4K, BLOCK_SIZE_4K, DISK_SIZE_16_MIB, HEAP_END_LBA_4K, fill_disk_to_nospace,
    read_all_sb_mirrors, read_slot_record, setup_disk, simulate_reboot, teardown, test_blob_id,
    write_raw_blob_blocks, write_raw_catalog, write_slot_record,
    write_superblock_with_uuid_and_epoch,
};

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
    let original_plaintext = write_raw_blob_blocks(HEAP_END_LBA_4K,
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
    let expected_plaintext = write_raw_blob_blocks(HEAP_END_LBA_4K,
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
    let expected_plaintext = write_raw_blob_blocks(HEAP_END_LBA_4K,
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
    let _plaintext = write_raw_blob_blocks(HEAP_END_LBA_4K,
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
