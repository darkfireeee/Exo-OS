//! One commit: the content, the journal, then the epoch.

use super::super::object_store;
use super::super::task_lock::wait_for_other_task;
use crate::fs::exofs::core::{
    DiskOffset, EpochFlags, EpochId, ExofsError, ExofsResult, EPOCH_MAX_OBJECTS,
};
use crate::fs::exofs::epoch::epoch_commit as durable_epoch_commit;
use crate::fs::exofs::storage::virtio_adapter;
use core::sync::atomic::Ordering;

// ─────────────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
use crate::fs::exofs::test_support::TestUnwrapExt;
use super::journal::{
    EpochJournalEntry, EpochJournalHeader, build_epoch_root, journal_entries,
    save_epoch_root_blob, save_journal,
};
use super::save_set::SaveSet;
use super::slots::{
    SlotReadOutcome, free_evicted_epoch_blobs, next_epoch_slot, read_single_epoch_slot,
    update_superblock_epoch_if_present,
};
use super::state::{COMMIT_LOCK, LAST_COMMITTED_SLOT, current_epoch, set_current_epoch};

// ─────────────────────────────────────────────────────────────────────────────
// Constants
// ─────────────────────────────────────────────────────────────────────────────

pub const EPOCH_MAGIC: u32 = 0x45_50_4F_43; // "EPOC"
pub const EPOCH_VERSION: u8 = 1;
pub const EPOCH_HDR_SIZE: usize = 40;
pub const EPOCH_MAX_ENTRIES: usize = 1024;

/// What a commit has made.
#[derive(Clone, Copy, Debug)]
pub struct EpochCommitResult {
    pub new_epoch: u64,
}

const _: () = assert!(core::mem::size_of::<EpochJournalHeader>() == EPOCH_HDR_SIZE);

pub(super) const EPOCH_ENTRY_SIZE: usize = core::mem::size_of::<EpochJournalEntry>();

fn commit_durable_epoch_if_disk(
    epoch_to_commit: u64,
    entries: &[EpochJournalEntry],
) -> ExofsResult<Option<u64>> {
    if !virtio_adapter::has_global_disk() {
        return Ok(None);
    }
    // FIX-EXOFS-ROB-1 (AUDIT-EXOFS §3): EPOCH-02 — a durable commit without a
    // registered NVMe flush hook would execute its 3 barriers as no-ops (false
    // durability, certain corruption on the next crash). A disk is present
    // (has_global_disk) but the block layer has not registered its flush: we
    // reject the commit instead of pretending it was made durable. The
    // dev-without-disk path is already short-circuited above (has_global_disk()==false).
    if !crate::fs::exofs::epoch::epoch_barriers::is_nvme_flush_registered() {
        return Err(ExofsError::NvmeFlushFailed);
    }
    let root = build_epoch_root(epoch_to_commit, entries)?;
    let root_blob = save_epoch_root_blob(epoch_to_commit, &root)?;
    let root_disk_offset =
        super::super::object_store::mapping_disk_offset(&root_blob)?.unwrap_or(DiskOffset::ZERO);
    let (prev_slot, slot_offset) = next_epoch_slot()?;
    let evicted_epoch_id = match read_single_epoch_slot(slot_offset) {
        SlotReadOutcome::Valid { epoch_id, .. } => Some(epoch_id),
        SlotReadOutcome::Empty
        | SlotReadOutcome::InvalidMagic
        | SlotReadOutcome::BadChecksum
        | SlotReadOutcome::IoError
        | SlotReadOutcome::Absent => None,
    };
    let get_current_epoch = || EpochId(epoch_to_commit);
    let advance_epoch = |next: EpochId| -> ExofsResult<()> {
        set_current_epoch(next.0);
        update_superblock_epoch_if_present(next.0)
    };
    let get_tsc = || crate::arch::time::read_ticks();
    let write_fn = |data: &[u8], offset: DiskOffset| -> ExofsResult<usize> {
        virtio_adapter::write_at_offset(offset, data)
    };
    let result = durable_epoch_commit::commit_epoch(durable_epoch_commit::CommitInput {
        root: &root,
        callbacks: durable_epoch_commit::CommitCallbacks {
            get_current_epoch: &get_current_epoch,
            advance_epoch: &advance_epoch,
            get_tsc: &get_tsc,
            write_fn: &write_fn,
        },
        root_disk_offset,
        slot_offset,
        prev_slot_offset: prev_slot,
        extra_flags: EpochFlags::default(),
    })?;
    LAST_COMMITTED_SLOT.store(result.slot_offset.0, Ordering::Release);
    free_evicted_epoch_blobs(evicted_epoch_id);
    Ok(Some(result.epoch_id.0))
}

/// Kernel-internal commit of the current epoch (writeback/fsync/sync hot path).
///
/// FIX-EXOFS-CORE-1 (AUDIT-EXOFS §2): `commit_epoch` was only triggered on
/// unmount ⇒ writes reached disk as isolated raw blobs, without an
/// EpochRecord to validate/roll them back (no atomicity, recovery pointless).
/// This entry point triggers the full transactional commit (flush dirty
/// blobs -> journal -> EpochRoot -> EpochRecord + 3 NVMe barriers) via the
/// same commit as shutdown, on the hot path.
///
/// `CommitInProgress` is returned if a concurrent commit is already running. The
/// periodic writeback can ignore it: what is not saved yet stays marked. A caller that
/// promises something to the user (`sync`, `fsync`) must use `commit_and_wait`.
pub fn commit_current_epoch() -> ExofsResult<EpochCommitResult> {
    let _guard = COMMIT_LOCK.try_lock().ok_or(ExofsError::CommitInProgress)?;
    let sealed_epoch = current_epoch();
    let set = SaveSet::with_the_copies()?;
    let entries = journal_entries(&set.blobs)?;
    if virtio_adapter::has_global_disk() {
        set.save()?;
    }
    drop(set);

    // Nothing reads the journal nor the root page. Their writes still count: each one saves the list of contents again,
    // so that both of its copies know the files of this commit, and fails on a disk that was refused. Tried without them:
    // a damaged copy lost the last save (`recovery/check.rs`), and a refused disk got a new record.
    // The content is safe at this point. An epoch describes a limited number of
    // objects: a larger commit takes several consecutive epochs.
    let mut epoch = sealed_epoch;
    let mut rest = entries.as_slice();
    loop {
        let (part, next) = rest.split_at(rest.len().min(EPOCH_MAX_OBJECTS));
        save_journal(epoch, part, 0)?;
        epoch = match commit_durable_epoch_if_disk(epoch, part)? {
            Some(durable) => durable,
            None => {
                let next_epoch = epoch.wrapping_add(1);
                set_current_epoch(next_epoch);
                next_epoch
            }
        };
        rest = next;
        if rest.is_empty() {
            break;
        }
    }
    Ok(EpochCommitResult { new_epoch: epoch })
}

/// Longest wait for a commit already running that does not move a single block any more.
/// As long as it does, however slow the disk is, the wait goes on.
#[cfg(not(test))]
const COMMIT_WAIT_NS: u64 = 60_000_000_000;
#[cfg(test)]
const COMMIT_WAIT_NS: u64 = 1_000_000_000;

/// Saves everything changed before the call; success means it is on the disk.
///
/// If a commit is already running, waits for it, then commits what it did not include.
pub fn commit_and_wait() -> ExofsResult<EpochCommitResult> {
    let mut waited = 0u64;
    let mut progress = object_store::transfer_progress();
    loop {
        match commit_current_epoch() {
            Err(ExofsError::CommitInProgress) if waited < COMMIT_WAIT_NS => {
                waited = waited.saturating_add(wait_for_other_task());
                let now = object_store::transfer_progress();
                if now != progress {
                    progress = now;
                    waited = 0;
                }
            }
            result => return result,
        }
    }
}
