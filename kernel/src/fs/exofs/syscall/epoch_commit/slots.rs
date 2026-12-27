//! The three places of the disk that say which epoch is the last one.

use crate::fs::exofs::cache::blob_cache::BLOB_CACHE;
use crate::fs::exofs::core::{DiskOffset, ExofsError, ExofsResult};
use crate::fs::exofs::epoch::epoch_record::EpochRecord;
use crate::fs::exofs::storage::{layout, superblock, superblock_backup, virtio_adapter};
use core::sync::atomic::Ordering;

// ─────────────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
use crate::fs::exofs::test_support::TestUnwrapExt;
use super::journal::{epoch_root_blob_id, journal_blob_id};
use super::state::LAST_COMMITTED_SLOT;

pub(super) fn next_epoch_slot() -> ExofsResult<(DiskOffset, DiskOffset)> {
    let prev = DiskOffset(LAST_COMMITTED_SLOT.load(Ordering::Acquire));
    let disk_size = virtio_adapter::default_global_disk_size_bytes();
    let slot_a = layout::epoch_slot_a();
    let slot_b = layout::epoch_slot_b();
    let slot_c = layout::epoch_slot_c(disk_size).unwrap_or(slot_a);
    let mut next = if prev == slot_a {
        slot_b
    } else if prev == slot_b {
        slot_c
    } else {
        slot_a
    };
    if next == slot_c && next != slot_a && super::super::object_store::is_slot_c_occupied() {
        next = slot_a;
    }
    Ok((prev, next))
}

/// Classification of an on-disk epoch slot after a read attempt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SlotReadOutcome {
    /// Valid `EpochRecord` at `offset` with `epoch_id`.
    Valid { offset: DiskOffset, epoch_id: u64 },
    /// Empty slot (magic = `0x0000_0000` or `0xFFFF_FFFF`).
    Empty,
    /// Invalid (unknown) magic in the slot header.
    InvalidMagic,
    /// Checksum mismatch on the slot record.
    BadChecksum,
    /// I/O error or short read while reading the slot.
    IoError,
    /// Slot does not exist on this disk (e.g., disk too small for slot C).
    Absent,
}

/// Reads and classifies a single 104-byte epoch slot at `offset`.
pub(super) fn read_single_epoch_slot(offset: DiskOffset) -> SlotReadOutcome {
    let data = match virtio_adapter::read_at_offset(offset, 104) {
        Ok(d) if d.len() == 104 => d,
        Ok(_) | Err(_) => return SlotReadOutcome::IoError,
    };
    let mut buf = [0u8; 104];
    buf.copy_from_slice(&data);
    match EpochRecord::from_bytes(&buf) {
        Ok(Some(record)) => SlotReadOutcome::Valid {
            offset,
            epoch_id: record.epoch_id().0,
        },
        Ok(None) => SlotReadOutcome::Empty,
        Err(ExofsError::InvalidMagic) => SlotReadOutcome::InvalidMagic,
        Err(ExofsError::ChecksumMismatch) => SlotReadOutcome::BadChecksum,
        Err(_) => SlotReadOutcome::IoError,
    }
}

/// Reads and classifies all three epoch slots (A, B, C) from the global disk.
///
/// Uses `virtio_adapter::default_global_disk_size_bytes()` — the same disk
/// size source as the write path (`next_epoch_slot`).
pub(crate) fn read_all_epoch_slots() -> [SlotReadOutcome; 3] {
    let disk_size = virtio_adapter::default_global_disk_size_bytes();
    let slot_c_offset = if super::super::object_store::is_slot_c_occupied() {
        None
    } else {
        layout::epoch_slot_c(disk_size).ok()
    };
    let offsets: [Option<DiskOffset>; 3] = [
        Some(layout::epoch_slot_a()),
        Some(layout::epoch_slot_b()),
        slot_c_offset,
    ];
    let mut outcomes = [SlotReadOutcome::Absent; 3];
    let mut i = 0usize;
    while i < 3 {
        outcomes[i] = match offsets[i] {
            Some(offset) => read_single_epoch_slot(offset),
            None => SlotReadOutcome::Absent,
        };
        i = i.wrapping_add(1);
    }
    outcomes
}

/// Extracts protected blob epochs (`E - 1`) from the three slot read outcomes.
///
/// Returns `(has_io_error, protected_blob_epochs)`.
///
/// Invariant: a valid slot with `epoch_id = E` references `journal_blob_id(E - 1)`
/// and `epoch_root_blob_id(E - 1)`. Using `checked_sub(1)`, an epoch_id of 0
/// protects nothing and never underflows. If any slot fails with `IoError`,
/// `has_io_error` is `true` and callers must not free any epoch blobs because
/// the unreadable slot may still reference them.
pub(crate) fn protected_blob_epochs_from_slots(
    slots: &[SlotReadOutcome; 3],
) -> (bool, [Option<u64>; 3]) {
    let mut protected = [None; 3];
    let mut i = 0usize;
    while i < 3 {
        match slots[i] {
            SlotReadOutcome::IoError => return (true, [None; 3]),
            SlotReadOutcome::Valid { epoch_id, .. } => {
                protected[i] = epoch_id.checked_sub(1);
            }
            SlotReadOutcome::Empty
            | SlotReadOutcome::InvalidMagic
            | SlotReadOutcome::BadChecksum
            | SlotReadOutcome::Absent => {}
        }
        i = i.wrapping_add(1);
    }
    (false, protected)
}

/// Invalidates cache entries and removes catalog mappings for the journal and
/// root blobs of `blob_epoch` (in RAM only; persisted by the next commit).
pub(crate) fn free_epoch_blob_pair(blob_epoch: u64) {
    let jid = journal_blob_id(blob_epoch);
    let rid = epoch_root_blob_id(blob_epoch);
    BLOB_CACHE.invalidate(&jid);
    BLOB_CACHE.invalidate(&rid);
    // `free_lba` performs no disk I/O: `Ok(None)` means the blob is absent from
    // the catalog (already cleaned or never created), and `Err(NoMemory)` only
    // happens if the in-RAM free-extents list cannot grow (`object_store`).
    // Even on `Err(NoMemory)`, the catalog entry has already been removed — only
    // its blocks cannot be recycled immediately. That is acceptable after an
    // already-durable commit (or during boot), which must not fail for this.
    let _ = super::super::object_store::OBJECT_STORE.free_lba(&jid);
    let _ = super::super::object_store::OBJECT_STORE.free_lba(&rid);
}

/// Frees the journal and root blobs referenced by `evicted_epoch_id` after
/// barrier 3 has durably overwritten its slot.
///
/// Invariant: an on-disk slot holding `epoch_id = E` references the blobs for
/// `E - 1`. We re-read all three slots (including the newly written slot) and
/// never free a blob epoch still protected by any valid slot or when any slot
/// cannot be read due to an I/O error.
pub(super) fn free_evicted_epoch_blobs(evicted_epoch_id: Option<u64>) {
    let Some(blob_epoch) = evicted_epoch_id.and_then(|e| e.checked_sub(1)) else {
        return;
    };
    let slots = read_all_epoch_slots();
    let (has_io_error, protected) = protected_blob_epochs_from_slots(&slots);
    if has_io_error {
        return;
    }
    let mut i = 0usize;
    while i < 3 {
        if protected[i] == Some(blob_epoch) {
            return;
        }
        i = i.wrapping_add(1);
    }
    free_epoch_blob_pair(blob_epoch);
}

pub(super) fn update_superblock_epoch_if_present(next_epoch: u64) -> ExofsResult<()> {
    if !virtio_adapter::has_global_disk() {
        return Ok(());
    }
    let disk_size = virtio_adapter::default_global_disk_size_bytes();
    if disk_size < superblock::MIN_DISK_SIZE {
        return Ok(());
    }
    let skip_mirror_end = super::super::object_store::is_sb_mirror_end_occupied();
    let read_fn = |offset: DiskOffset, buf: &mut [u8]| -> ExofsResult<usize> {
        let data = virtio_adapter::read_at_offset(offset, buf.len())?;
        if data.len() != buf.len() {
            return Err(ExofsError::IoError);
        }
        buf.copy_from_slice(&data);
        Ok(data.len())
    };
    let recovered =
        match superblock_backup::recover_superblock(disk_size, skip_mirror_end, &read_fn) {
            Ok(result) => result,
            Err(ExofsError::BadMagic)
            | Err(ExofsError::InvalidMagic)
            | Err(ExofsError::CorruptFilesystem)
            | Err(ExofsError::InvalidState)
            | Err(ExofsError::IoError) => return Ok(()),
            Err(err) => return Err(err),
        };
    let mut sb = recovered.superblock;
    if sb.epoch_current >= next_epoch {
        return Ok(());
    }
    sb.epoch_current = next_epoch;
    sb.last_commit_time = crate::arch::time::read_ticks();
    sb.finalize();
    let write_fn = |data: &[u8], offset: DiskOffset| -> ExofsResult<usize> {
        virtio_adapter::write_at_offset(offset, data)
    };
    let _ = superblock_backup::write_superblock_mirrors(
        &sb,
        disk_size,
        skip_mirror_end,
        &write_fn,
    )?;
    virtio_adapter::flush_global_disk()
}
