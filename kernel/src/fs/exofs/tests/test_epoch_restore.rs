//! test_epoch_restore.rs — ExoFS boot epoch restore & stale epoch blob cleanup tests.
//!
//! Covers all 7 test families plus the edge cases required by the plan:
//! - Slot A / B / C restoration and rotation continuity
//! - Corrupted best slot (invalid magic, bad checksum) fallback
//! - Superblock epoch_current overriding older slots
//! - Unreadable/corrupted root page does not break boot or reset epoch
//! - Virgin disk defaults to epoch 1
//! - Bounded epoch catalog entries across 50 commits with reboots (checked every commit & reboot)
//! - Boot cleanup of legacy pre-fix epoch blobs
//! - FORCE commits sharing or rewriting an epoch preserve live blobs
//! - Slot C offset uses real disk size rather than caller's disk_size_bytes hint
//! - Bounded catalog at high epoch numbers (10_000+)
//! - I/O errors on any slot prevent blob freeing both at commit and at boot

extern crate alloc;

use alloc::sync::Arc;
use core::sync::atomic::{AtomicU64, Ordering};

use super::support::{install_mock_disk, reset_state, MockBlockDevice};
use crate::fs::exofs::cache::blob_cache::BLOB_CACHE;
use crate::fs::exofs::core::{
    BlobId, DiskOffset, EpochFlags, EpochId, ExofsError, ExofsResult, ObjectId,
};
use crate::fs::exofs::crypto::at_rest;
use crate::fs::exofs::epoch::epoch_barriers::register_nvme_flush_fn;
use crate::fs::exofs::epoch::epoch_record::EpochRecord;
use crate::fs::exofs::epoch::epoch_root::verify_epoch_root_page;
use crate::fs::exofs::epoch::epoch_root_chain::EPOCH_ROOT_PAGE_SIZE;
use crate::fs::exofs::recovery::boot_recovery::{boot_recovery_sequence, BlockDevice};
use crate::fs::exofs::storage::superblock::ExoSuperblockDisk;
use crate::fs::exofs::storage::{layout, superblock_backup, virtio_adapter};
use crate::fs::exofs::syscall::epoch_commit::{
    self, commit_current_epoch, current_epoch, do_shutdown_commit, epoch_flags,
    reset_epoch_counter, EpochCommitArgs,
};
use crate::fs::exofs::syscall::object_fd::OBJECT_TABLE;
use crate::fs::exofs::syscall::object_store::{self, OBJECT_STORE};

const BLOCK_SIZE: u32 = 512;
const BLOCKS_4_MIB: usize = 8_192;
const BLOCKS_8_MIB: usize = 16_384;
const BLOCKS_16_MIB: usize = 32_768;

const DISK_SIZE_4_MIB: u64 = (BLOCK_SIZE as u64) * (BLOCKS_4_MIB as u64);
const DISK_SIZE_16_MIB: u64 = (BLOCK_SIZE as u64) * (BLOCKS_16_MIB as u64);

/// Wrapper around `MockBlockDevice` that injects `ExofsError::IoError` on reads
/// targeting a configurable LBA (`u64::MAX` disables fault injection).
struct FaultyBlockDevice {
    inner: MockBlockDevice,
    fail_read_lba: AtomicU64,
}

impl FaultyBlockDevice {
    fn new(block_size: u32, blocks: usize) -> Self {
        Self {
            inner: MockBlockDevice::new(block_size, blocks),
            fail_read_lba: AtomicU64::new(u64::MAX),
        }
    }

    fn set_fail_read_lba(&self, lba: u64) {
        self.fail_read_lba.store(lba, Ordering::Release);
    }

    fn clear_fail_read_lba(&self) {
        self.fail_read_lba.store(u64::MAX, Ordering::Release);
    }
}

impl BlockDevice for FaultyBlockDevice {
    fn read_block(&self, lba: u64, buf: &mut [u8]) -> ExofsResult<()> {
        if self.fail_read_lba.load(Ordering::Acquire) == lba {
            return Err(ExofsError::IoError);
        }
        self.inner.read_block(lba, buf)
    }

    fn write_block(&self, lba: u64, buf: &[u8]) -> ExofsResult<()> {
        self.inner.write_block(lba, buf)
    }

    fn block_size(&self) -> u32 {
        self.inner.block_size()
    }

    fn total_blocks(&self) -> u64 {
        self.inner.total_blocks()
    }

    fn flush(&self) -> ExofsResult<()> {
        self.inner.flush()
    }
}

/// Sets up a clean mock disk and registers the global disk flush hook.
fn setup_disk(blocks: usize) -> Arc<MockBlockDevice> {
    reset_state();
    reset_epoch_counter();
    let dev = install_mock_disk(BLOCK_SIZE, blocks);
    register_nvme_flush_fn(virtio_adapter::flush_global_disk);
    dev
}

/// Cleans up RAM and global disk state at the end of a test.
fn teardown() {
    reset_state();
    reset_epoch_counter();
}

/// Simulates a reboot: clears all RAM state while preserving disk contents,
/// then runs `boot_recovery_sequence()`.
fn simulate_reboot() {
    BLOB_CACHE.flush_all_force();
    OBJECT_TABLE.reset_all();
    OBJECT_STORE.reset_all();
    reset_epoch_counter();
    boot_recovery_sequence().expect("boot_recovery_sequence failed on reboot");
}

/// Reads and parses a valid `EpochRecord` from `offset`, or returns `None`.
fn read_slot_record(offset: DiskOffset) -> Option<EpochRecord> {
    let data = virtio_adapter::read_at_offset(offset, 104).ok()?;
    if data.len() != 104 {
        return None;
    }
    let mut buf = [0u8; 104];
    buf.copy_from_slice(&data);
    EpochRecord::from_bytes(&buf).ok().flatten()
}

/// Writes a valid superblock mirror set with the given `epoch_current`.
fn write_superblock_with_epoch(disk_size: u64, epoch_current: u64) {
    let mut sb = ExoSuperblockDisk::new_volume(disk_size, b"exofs-test", [0x42; 16], 1);
    sb.epoch_current = epoch_current;
    sb.finalize();
    let write_fn = |data: &[u8], offset: DiskOffset| -> ExofsResult<usize> {
        virtio_adapter::write_at_offset(offset, data)
    };
    superblock_backup::write_superblock_mirrors(&sb, disk_size, false, &write_fn)
        .expect("write_superblock_mirrors failed");
}

/// Counts catalog entries belonging to epoch journal/root blobs in `start..=end`.
fn count_epoch_catalog_entries(start: u64, end: u64) -> usize {
    let mut count = 0usize;
    let mut ep = start;
    while ep <= end {
        if OBJECT_STORE
            .lookup(&epoch_commit::journal_blob_id(ep))
            .is_some()
        {
            count += 1;
        }
        if OBJECT_STORE
            .lookup(&epoch_commit::epoch_root_blob_id(ep))
            .is_some()
        {
            count += 1;
        }
        ep = ep.wrapping_add(1);
    }
    count
}

/// Reads an `EpochRoot` page directly from `root_offset` on disk, decrypting
/// block-by-block when at-rest encryption is active (always enabled under
/// `cfg(test)` via `volume_secret`), then checks magic + checksum via
/// `verify_epoch_root_page`.
fn read_and_verify_root_page(root_blob: &BlobId, root_offset: DiskOffset) {
    assert!(root_offset.0 > 0, "slot has zero root_offset");
    let mut page = virtio_adapter::read_at_offset(root_offset, EPOCH_ROOT_PAGE_SIZE)
        .expect("failed to read epoch root page from disk");
    if let Some(key) = at_rest::blob_at_rest_key(root_blob) {
        let bs = BLOCK_SIZE as usize;
        let mut off = 0usize;
        while off < page.len() {
            let end = (off + bs).min(page.len());
            at_rest::xor_block(&key, root_blob, off as u64, &mut page[off..end]);
            off += bs;
        }
    }
    verify_epoch_root_page(&page).expect("epoch root page failed verification");
}

/// Verifies that every valid on-disk slot has its `E - 1` root blob in the
/// catalog AND its on-disk root page passes `verify_epoch_root_page`.
fn assert_valid_slots_roots_intact(disk_size: u64) {
    let offsets = [
        layout::epoch_slot_a(),
        layout::epoch_slot_b(),
        layout::epoch_slot_c(disk_size).expect("disk large enough for slot C"),
    ];
    for offset in offsets {
        let Some(rec) = read_slot_record(offset) else {
            continue;
        };
        let eid = rec.epoch_id().0;
        let blob_epoch = eid
            .checked_sub(1)
            .expect("valid committed slot must have epoch_id >= 1");
        let root_blob = epoch_commit::epoch_root_blob_id(blob_epoch);
        let mapping = OBJECT_STORE.lookup(&root_blob).unwrap_or_else(|| {
            panic!(
                "root blob for epoch {} (referenced by slot epoch {}) missing from catalog",
                blob_epoch, eid
            )
        });
        let root_off = rec.root_offset();
        assert_eq!(
            mapping.base_lba.saturating_mul(mapping.block_size as u64),
            root_off.0,
            "catalog mapping offset diverged from slot root_offset for epoch {}",
            eid
        );
        read_and_verify_root_page(&root_blob, root_off);
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Family 1: Restore from slot A, B, C and continue rotation
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn epoch_restore_last_commit_slot_a() {
    let _dev = setup_disk(BLOCKS_4_MIB);

    let r1 = commit_current_epoch().expect("commit 1 failed");
    assert_eq!(r1.new_epoch, 2);
    assert_eq!(
        read_slot_record(layout::epoch_slot_a())
            .expect("slot A valid")
            .epoch_id()
            .0,
        2
    );

    simulate_reboot();
    assert_eq!(current_epoch(), 2);

    let r2 = commit_current_epoch().expect("commit 2 after reboot failed");
    assert_eq!(r2.new_epoch, 3);
    assert_eq!(
        read_slot_record(layout::epoch_slot_b())
            .expect("slot B written next")
            .epoch_id()
            .0,
        3
    );
    assert_eq!(
        read_slot_record(layout::epoch_slot_a())
            .expect("slot A preserved")
            .epoch_id()
            .0,
        2
    );

    teardown();
}

#[test]
fn epoch_restore_last_commit_slot_b() {
    let _dev = setup_disk(BLOCKS_4_MIB);

    assert_eq!(commit_current_epoch().expect("commit 1").new_epoch, 2);
    assert_eq!(commit_current_epoch().expect("commit 2").new_epoch, 3);

    simulate_reboot();
    assert_eq!(current_epoch(), 3);

    let r3 = commit_current_epoch().expect("commit 3 after reboot failed");
    assert_eq!(r3.new_epoch, 4);
    let slot_c = layout::epoch_slot_c(DISK_SIZE_4_MIB).expect("slot C offset");
    assert_eq!(
        read_slot_record(slot_c)
            .expect("slot C written next")
            .epoch_id()
            .0,
        4
    );

    teardown();
}

#[test]
fn epoch_restore_last_commit_slot_c() {
    let _dev = setup_disk(BLOCKS_4_MIB);

    assert_eq!(commit_current_epoch().expect("commit 1").new_epoch, 2);
    assert_eq!(commit_current_epoch().expect("commit 2").new_epoch, 3);
    assert_eq!(commit_current_epoch().expect("commit 3").new_epoch, 4);

    simulate_reboot();
    assert_eq!(current_epoch(), 4);

    let r4 = commit_current_epoch().expect("commit 4 after reboot failed");
    assert_eq!(r4.new_epoch, 5);
    assert_eq!(
        read_slot_record(layout::epoch_slot_a())
            .expect("slot A wrapped next")
            .epoch_id()
            .0,
        5
    );

    teardown();
}

// ─────────────────────────────────────────────────────────────────────────────
// Family 2: Corrupted best slot (invalid magic, bad checksum) -> fallback
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn epoch_restore_corrupted_magic() {
    // 4 MiB disk has no superblock (< MIN_DISK_SIZE), so slot B (epoch 3) wins.
    let _dev = setup_disk(BLOCKS_4_MIB);

    assert_eq!(commit_current_epoch().expect("commit 1").new_epoch, 2);
    assert_eq!(commit_current_epoch().expect("commit 2").new_epoch, 3);
    assert_eq!(commit_current_epoch().expect("commit 3").new_epoch, 4);

    let slot_c = layout::epoch_slot_c(DISK_SIZE_4_MIB).expect("slot C offset");
    let bad_magic = 0xDEAD_BEEFu32.to_le_bytes();
    virtio_adapter::write_at_offset(slot_c, &bad_magic).expect("corrupt slot C magic");

    simulate_reboot();
    assert_eq!(current_epoch(), 3);

    teardown();
}

#[test]
fn epoch_restore_corrupted_checksum() {
    // 4 MiB disk has no superblock (< MIN_DISK_SIZE), so slot B (epoch 3) wins.
    let _dev = setup_disk(BLOCKS_4_MIB);

    assert_eq!(commit_current_epoch().expect("commit 1").new_epoch, 2);
    assert_eq!(commit_current_epoch().expect("commit 2").new_epoch, 3);
    assert_eq!(commit_current_epoch().expect("commit 3").new_epoch, 4);

    let slot_c = layout::epoch_slot_c(DISK_SIZE_4_MIB).expect("slot C offset");
    let mut raw = virtio_adapter::read_at_offset(slot_c, 104).expect("read slot C");
    raw[50] ^= 0xFF;
    virtio_adapter::write_at_offset(slot_c, &raw).expect("corrupt slot C body");

    simulate_reboot();
    assert_eq!(current_epoch(), 3);

    teardown();
}

// ─────────────────────────────────────────────────────────────────────────────
// Family 3: Superblock epoch_current > slots -> superblock wins
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn epoch_restore_superblock_wins() {
    // >= 16 MiB required so superblock mirrors are read and written.
    let _dev = setup_disk(BLOCKS_16_MIB);

    assert_eq!(commit_current_epoch().expect("commit 1").new_epoch, 2);
    assert_eq!(commit_current_epoch().expect("commit 2").new_epoch, 3);
    assert_eq!(commit_current_epoch().expect("commit 3").new_epoch, 4);

    write_superblock_with_epoch(DISK_SIZE_16_MIB, 10);

    simulate_reboot();
    assert_eq!(current_epoch(), 10);

    let next = commit_current_epoch().expect("commit after superblock restore");
    assert_eq!(next.new_epoch, 11);

    teardown();
}

// ─────────────────────────────────────────────────────────────────────────────
// Family 4: Unreadable / encrypted root page does not break boot or reset epoch
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn epoch_restore_unreadable_root() {
    let _dev = setup_disk(BLOCKS_4_MIB);

    assert_eq!(commit_current_epoch().expect("commit 1").new_epoch, 2);
    let rec = read_slot_record(layout::epoch_slot_a()).expect("slot A valid");
    let root_off = rec.root_offset();
    assert!(root_off.0 > 0);

    // Overwrite root page with unreadable garbage (simulating encrypted/corrupt root).
    let garbage = alloc::vec![0xA5u8; EPOCH_ROOT_PAGE_SIZE];
    virtio_adapter::write_at_offset(root_off, &garbage).expect("corrupt root page");

    simulate_reboot();
    assert_eq!(current_epoch(), 2);

    teardown();
}

// ─────────────────────────────────────────────────────────────────────────────
// Family 5: Virgin disk -> epoch 1, Ok(())
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn epoch_restore_virgin_disk() {
    let _dev = setup_disk(BLOCKS_4_MIB);

    let res = boot_recovery_sequence();
    assert!(res.is_ok());
    assert_eq!(current_epoch(), 1);

    teardown();
}

// ─────────────────────────────────────────────────────────────────────────────
// Family 6: Many commits with interleaved reboots -> bounded catalog & intact roots
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn epoch_blob_bounded_catalog() {
    let _dev = setup_disk(BLOCKS_4_MIB);

    for step in 1u64..=50 {
        let res = commit_current_epoch().expect("commit failed during bounded catalog test");
        assert_eq!(res.new_epoch, step + 1);

        // Verify AFTER EVERY COMMIT (catches wrong E_old vs E_old - 1 immediately).
        let entries = count_epoch_catalog_entries(0, 100);
        assert!(
            entries <= 8,
            "after commit {}: epoch catalog entries = {} (> 8)",
            step,
            entries
        );
        assert_valid_slots_roots_intact(DISK_SIZE_4_MIB);

        if step % 5 == 0 {
            simulate_reboot();
            assert_eq!(current_epoch(), step + 1);

            let after_reboot = count_epoch_catalog_entries(0, 100);
            assert!(
                after_reboot <= 8,
                "after reboot at step {}: epoch catalog entries = {} (> 8)",
                step,
                after_reboot
            );
            assert_valid_slots_roots_intact(DISK_SIZE_4_MIB);
        }
    }

    teardown();
}

// ─────────────────────────────────────────────────────────────────────────────
// Family 7: Legacy disk with accumulated old epoch blobs -> cleaned at boot
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn epoch_cleanup_old_blobs_at_boot() {
    let _dev = setup_disk(BLOCKS_4_MIB);
    object_store::load_catalog_from_global_disk().expect("load blank catalog");

    let heap_end_4_mib = layout::heap_end_lba(DISK_SIZE_4_MIB, BLOCK_SIZE as u64)
        .expect("4 MiB disk has valid heap_end_lba");

    // Populate catalog with legacy blobs for epochs 1..=20.
    for ep in 1u64..=20 {
        let jid = epoch_commit::journal_blob_id(ep);
        let jw = OBJECT_STORE
            .begin_active_write(jid)
            .expect("begin legacy journal write");
        let jkind = OBJECT_STORE
            .allocate_for_write(jw, jid, 512, BLOCK_SIZE, heap_end_4_mib, false)
            .expect("allocate legacy journal blob")
            .expect("legacy journal write not cancelled");
        assert_eq!(
            OBJECT_STORE
                .publish_allocation(jw, jid, jkind, heap_end_4_mib)
                .expect("publish legacy journal blob"),
            object_store::PublishOutcome::Published
        );

        let rid = epoch_commit::epoch_root_blob_id(ep);
        let rw = OBJECT_STORE
            .begin_active_write(rid)
            .expect("begin legacy root write");
        let rkind = OBJECT_STORE
            .allocate_for_write(
                rw,
                rid,
                EPOCH_ROOT_PAGE_SIZE as u64,
                BLOCK_SIZE,
                heap_end_4_mib,
                false,
            )
            .expect("allocate legacy root blob")
            .expect("legacy root write not cancelled");
        assert_eq!(
            OBJECT_STORE
                .publish_allocation(rw, rid, rkind, heap_end_4_mib)
                .expect("publish legacy root blob"),
            object_store::PublishOutcome::Published
        );
    }
    object_store::persist_catalog_to_global_disk().expect("persist legacy catalog");

    // Write 3 valid slots for epochs 18, 19, 20 (protecting blob epochs 17, 18, 19).
    let slot_a = layout::epoch_slot_a();
    let slot_b = layout::epoch_slot_b();
    let slot_c = layout::epoch_slot_c(DISK_SIZE_4_MIB).expect("slot C offset");
    let slots_spec = [(slot_a, 18u64), (slot_b, 19u64), (slot_c, 20u64)];
    for (offset, eid) in slots_spec {
        let rec = EpochRecord::new(
            EpochId(eid),
            EpochFlags::COMMITTED,
            eid * 100,
            ObjectId([eid as u8; 32]),
            DiskOffset(1024 * 1024),
            DiskOffset::ZERO,
        );
        virtio_adapter::write_at_offset(offset, &rec.to_bytes()).expect("write legacy slot");
    }

    simulate_reboot();
    assert_eq!(current_epoch(), 20);

    // Epochs 1..=16 must be freed.
    for ep in 1u64..=16 {
        assert!(
            OBJECT_STORE
                .lookup(&epoch_commit::journal_blob_id(ep))
                .is_none(),
            "legacy journal blob for epoch {} was not cleaned",
            ep
        );
        assert!(
            OBJECT_STORE
                .lookup(&epoch_commit::epoch_root_blob_id(ep))
                .is_none(),
            "legacy root blob for epoch {} was not cleaned",
            ep
        );
    }

    // Protected blob epochs 17, 18, 19 must remain intact.
    for ep in 17u64..=19 {
        assert!(
            OBJECT_STORE
                .lookup(&epoch_commit::journal_blob_id(ep))
                .is_some(),
            "protected journal blob for epoch {} was erroneously freed",
            ep
        );
        assert!(
            OBJECT_STORE
                .lookup(&epoch_commit::epoch_root_blob_id(ep))
                .is_some(),
            "protected root blob for epoch {} was erroneously freed",
            ep
        );
    }

    teardown();
}

// ─────────────────────────────────────────────────────────────────────────────
// Extra edge cases (FORCE commits, real disk size for slot C, high epoch, I/O errors)
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn epoch_restore_force_same_epoch() {
    let _dev = setup_disk(BLOCKS_4_MIB);

    // 2 normal commits: slot A = 2 (blob 1), slot B = 3 (blob 2).
    assert_eq!(commit_current_epoch().expect("commit 1").new_epoch, 2);
    assert_eq!(commit_current_epoch().expect("commit 2").new_epoch, 3);

    // FORCE commit with epoch_id = 2 -> writes slot C = 3 (also references blob 2).
    let force_args = EpochCommitArgs {
        flags: epoch_flags::FORCE,
        _pad: 0,
        epoch_id: 2,
        checksum: 0,
        hints: 0,
    };
    let force_res = do_shutdown_commit(&force_args).expect("FORCE commit failed");
    assert_eq!(force_res.new_epoch, 3);
    let slot_c = layout::epoch_slot_c(DISK_SIZE_4_MIB).expect("slot C offset");
    assert_eq!(
        read_slot_record(slot_c).expect("slot C valid").epoch_id().0,
        3
    );
    assert!(OBJECT_STORE
        .lookup(&epoch_commit::journal_blob_id(2))
        .is_some());
    assert!(OBJECT_STORE
        .lookup(&epoch_commit::epoch_root_blob_id(2))
        .is_some());

    // Normal commit: overwrites slot A (2 -> 4). Now A=4, B=3, C=3.
    assert_eq!(commit_current_epoch().expect("commit A=4").new_epoch, 4);

    // Normal commit: overwrites slot B (3 -> 5), evicting epoch 3 (blob 2),
    // while slot C STILL holds epoch 3 -> blob 2 MUST stay protected.
    assert_eq!(commit_current_epoch().expect("commit B=5").new_epoch, 5);
    assert!(
        OBJECT_STORE
            .lookup(&epoch_commit::journal_blob_id(2))
            .is_some(),
        "blob 2 journal freed while slot C still holds epoch 3"
    );
    assert!(
        OBJECT_STORE
            .lookup(&epoch_commit::epoch_root_blob_id(2))
            .is_some(),
        "blob 2 root freed while slot C still holds epoch 3"
    );
    assert_valid_slots_roots_intact(DISK_SIZE_4_MIB);

    // Normal commit: overwrites slot C (3 -> 6). Now A=4, B=5, C=6 -> blob 2 freed.
    assert_eq!(commit_current_epoch().expect("commit C=6").new_epoch, 6);
    assert!(
        OBJECT_STORE
            .lookup(&epoch_commit::journal_blob_id(2))
            .is_none(),
        "blob 2 journal should be freed once slot C is evicted"
    );
    assert!(
        OBJECT_STORE
            .lookup(&epoch_commit::epoch_root_blob_id(2))
            .is_none(),
        "blob 2 root should be freed once slot C is evicted"
    );

    teardown();
}

#[test]
fn epoch_force_rewrite_same_epoch_keeps_blobs() {
    let _dev = setup_disk(BLOCKS_4_MIB);

    // 3 normal commits -> A=2 (blob 1), B=3 (blob 2), C=4 (blob 3).
    assert_eq!(commit_current_epoch().expect("commit 1").new_epoch, 2);
    assert_eq!(commit_current_epoch().expect("commit 2").new_epoch, 3);
    assert_eq!(commit_current_epoch().expect("commit 3").new_epoch, 4);

    // FORCE commit with epoch_id = 1 overwrites slot A with epoch 2 (same as evicted).
    let force_args = EpochCommitArgs {
        flags: epoch_flags::FORCE,
        _pad: 0,
        epoch_id: 1,
        checksum: 0,
        hints: 0,
    };
    let res = do_shutdown_commit(&force_args).expect("FORCE commit epoch_id=1 failed");
    assert_eq!(res.new_epoch, 2);

    // Blobs for epoch 1 must still be present and slot A's root page must verify.
    assert!(
        OBJECT_STORE
            .lookup(&epoch_commit::journal_blob_id(1))
            .is_some(),
        "epoch 1 journal freed despite newly written slot A referencing epoch 2"
    );
    assert!(
        OBJECT_STORE
            .lookup(&epoch_commit::epoch_root_blob_id(1))
            .is_some(),
        "epoch 1 root freed despite newly written slot A referencing epoch 2"
    );
    let rec_a = read_slot_record(layout::epoch_slot_a()).expect("slot A valid");
    assert_eq!(rec_a.epoch_id().0, 2);
    read_and_verify_root_page(&epoch_commit::epoch_root_blob_id(1), rec_a.root_offset());

    teardown();
}

#[test]
fn epoch_restore_slot_c_uses_real_disk_size() {
    let _dev = setup_disk(BLOCKS_8_MIB);

    // 3 commits -> slot C is at 8 MiB - 8 KiB.
    assert_eq!(commit_current_epoch().expect("commit 1").new_epoch, 2);
    assert_eq!(commit_current_epoch().expect("commit 2").new_epoch, 3);
    assert_eq!(commit_current_epoch().expect("commit 3").new_epoch, 4);

    // Reboot and verify recovery locates slot C using the real 8 MiB disk size.
    simulate_reboot();
    assert_eq!(current_epoch(), 4);

    teardown();
}

#[test]
fn epoch_high_epoch_bounded() {
    // >= 16 MiB required so superblock mirrors are read and written.
    let _dev = setup_disk(BLOCKS_16_MIB);

    write_superblock_with_epoch(DISK_SIZE_16_MIB, 10_000);
    simulate_reboot();
    assert_eq!(current_epoch(), 10_000);

    for step in 1u64..=20 {
        let res = commit_current_epoch().expect("high-epoch commit failed");
        assert_eq!(res.new_epoch, 10_000 + step);

        let entries_after_commit = count_epoch_catalog_entries(9_990, 10_040);
        assert!(
            entries_after_commit <= 8,
            "high-epoch commit {}: catalog entries = {} (> 8)",
            step,
            entries_after_commit
        );
        assert_valid_slots_roots_intact(DISK_SIZE_16_MIB);

        simulate_reboot();
        assert_eq!(current_epoch(), 10_000 + step);

        let entries_after_reboot = count_epoch_catalog_entries(9_990, 10_040);
        assert!(
            entries_after_reboot <= 8,
            "high-epoch reboot {}: catalog entries = {} (> 8)",
            step,
            entries_after_reboot
        );
        assert_valid_slots_roots_intact(DISK_SIZE_16_MIB);
    }

    teardown();
}

#[test]
fn epoch_commit_io_error_frees_nothing() {
    reset_state();
    reset_epoch_counter();
    let faulty = Arc::new(FaultyBlockDevice::new(BLOCK_SIZE, BLOCKS_4_MIB));
    virtio_adapter::set_global_disk_for_test(faulty.clone());
    register_nvme_flush_fn(virtio_adapter::flush_global_disk);

    // 3 commits: A=2 (blob 1), B=3 (blob 2), C=4 (blob 3).
    assert_eq!(commit_current_epoch().expect("commit 1").new_epoch, 2);
    assert_eq!(commit_current_epoch().expect("commit 2").new_epoch, 3);
    assert_eq!(commit_current_epoch().expect("commit 3").new_epoch, 4);

    // Inject I/O error on slot B's LBA; commit 4 overwrites slot A (evicting epoch 2 / blob 1).
    let slot_b_lba = layout::epoch_slot_b().0 / (BLOCK_SIZE as u64);
    faulty.set_fail_read_lba(slot_b_lba);

    let r4 = commit_current_epoch().expect("commit 4 to slot A should succeed");
    assert_eq!(r4.new_epoch, 5);

    faulty.clear_fail_read_lba();

    // Because slot B could not be read, nothing must have been freed.
    assert!(
        OBJECT_STORE
            .lookup(&epoch_commit::journal_blob_id(1))
            .is_some(),
        "blob 1 journal was freed despite slot B I/O error"
    );
    assert!(
        OBJECT_STORE
            .lookup(&epoch_commit::epoch_root_blob_id(1))
            .is_some(),
        "blob 1 root was freed despite slot B I/O error"
    );

    teardown();
}

#[test]
fn epoch_boot_io_error_frees_nothing() {
    reset_state();
    reset_epoch_counter();
    let faulty = Arc::new(FaultyBlockDevice::new(BLOCK_SIZE, BLOCKS_4_MIB));
    virtio_adapter::set_global_disk_for_test(faulty.clone());
    register_nvme_flush_fn(virtio_adapter::flush_global_disk);

    // 3 commits: A=2 (blob 1, oldest), B=3 (blob 2), C=4 (blob 3).
    assert_eq!(commit_current_epoch().expect("commit 1").new_epoch, 2);
    assert_eq!(commit_current_epoch().expect("commit 2").new_epoch, 3);
    assert_eq!(commit_current_epoch().expect("commit 3").new_epoch, 4);

    // Inject I/O error on slot A (the oldest slot) during boot.
    let slot_a_lba = layout::epoch_slot_a().0 / (BLOCK_SIZE as u64);
    faulty.set_fail_read_lba(slot_a_lba);

    simulate_reboot();
    // Boot still succeeds and restores epoch from the readable slots (slot C = 4).
    assert_eq!(current_epoch(), 4);

    // Because slot A had an I/O error, boot cleanup must NOT free slot A's blobs (epoch 1).
    assert!(
        OBJECT_STORE
            .lookup(&epoch_commit::epoch_root_blob_id(1))
            .is_some(),
        "oldest unreadable slot A's root blob (epoch 1) was freed at boot"
    );
    assert!(
        OBJECT_STORE
            .lookup(&epoch_commit::journal_blob_id(1))
            .is_some(),
        "oldest unreadable slot A's journal blob (epoch 1) was freed at boot"
    );

    // Once the I/O error clears, slot A's root page is still readable and valid.
    faulty.clear_fail_read_lba();
    assert_valid_slots_roots_intact(DISK_SIZE_4_MIB);

    teardown();
}
