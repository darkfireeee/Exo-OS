//! Records that a program could have written where the system looks.

use crate::fs::exofs::core::{DiskOffset, EpochFlags, EpochId, ExofsError, ExofsResult, ObjectId};
use crate::fs::exofs::epoch::epoch_record::EpochRecord;
use crate::fs::exofs::storage::superblock::ExoSuperblockDisk;
use crate::fs::exofs::storage::superblock_backup::{self, MirrorIndex, MirrorStatus};
use crate::fs::exofs::storage::{layout, virtio_adapter};
use crate::fs::exofs::syscall::epoch_commit::{commit_current_epoch, current_epoch};
use crate::fs::exofs::syscall::object_store::{self, PersistedBlobMapping};
use super::support::{
    BLOCKS_16_MIB_4K, BLOCK_SIZE_4K, DISK_SIZE_16_MIB, HEAP_END_LBA_4K, SB_END_LBA_4K,
    SLOT_C_LBA_4K, read_slot_record, setup_disk, simulate_reboot, teardown, test_blob_id,
    write_raw_blob_blocks, write_raw_catalog, write_slot_record,
    write_superblock_with_uuid_and_epoch,
};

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
        write_raw_blob_blocks(SLOT_C_LBA_4K, &raw_on_disk, bs);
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
        write_raw_blob_blocks(SB_END_LBA_4K, &raw_on_disk, bs);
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
