//! epoch_commit.rs — SYS_EXOFS_EPOCH_COMMIT (518)
//!
//! Commits an ExoFS epoch: seals the journal, advances the counter,
//! invalidates stale cache entries.
//! RECUR-01 / OOM-02 / ARITH-02.

use super::{attributes, blob_names};
use super::object_store::{self, BlobWrite, PublishOutcome, WriteTickets};
use super::task_lock::{wait_for_other_task, TaskLock};
use super::validation::{
    copy_kernel_bytes_to_struct, copy_struct_from_user, exofs_err_to_errno, kernel_struct_to_bytes,
    write_user_struct, CapabilityType, EFAULT,
};
use crate::fs::exofs::cache::blob_cache::{BlobSnapshot, BLOB_CACHE};
use crate::fs::exofs::core::types::{object_id_from_blob_id, BlobId};
use crate::fs::exofs::core::{
    DiskOffset, EpochFlags, EpochId, ExofsError, ExofsResult, EPOCH_MAX_OBJECTS,
};
use crate::fs::exofs::crypto::key_storage;
use crate::fs::exofs::epoch::epoch_commit as durable_epoch_commit;
use crate::fs::exofs::epoch::epoch_record::EpochRecord;
use crate::fs::exofs::epoch::epoch_root::{EpochRootEntry, EpochRootInMemory};
use crate::fs::exofs::epoch::epoch_root_chain::{
    rebuild_chain_offsets, serialize_epoch_root_chain, EPOCH_ROOT_PAGE_SIZE,
};
use crate::fs::exofs::path::path_index::is_directory_list;
use crate::fs::exofs::storage::{layout, superblock, superblock_backup, virtio_adapter};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};

// ─────────────────────────────────────────────────────────────────────────────
// Constants
// ─────────────────────────────────────────────────────────────────────────────

pub const EPOCH_MAGIC: u32 = 0x45_50_4F_43; // "EPOC"
pub const EPOCH_VERSION: u8 = 1;
pub const EPOCH_HDR_SIZE: usize = 40;
pub const EPOCH_MAX_ENTRIES: usize = 1024;
pub const EPOCH_JOURNAL_KEY: &[u8] = b"EPOCH_JOURNAL";

// ─────────────────────────────────────────────────────────────────────────────
// Global state of the current epoch
// ─────────────────────────────────────────────────────────────────────────────

static CURRENT_EPOCH: AtomicU64 = AtomicU64::new(1);
/// Right to commit, held by one task at a time.
static COMMIT_LOCK: TaskLock = TaskLock::new();
static LAST_COMMITTED_SLOT: AtomicU64 = AtomicU64::new(0);

/// Returns the current epoch.
pub fn current_epoch() -> u64 {
    CURRENT_EPOCH.load(Ordering::Acquire)
}

/// Restores the current epoch from recovery or a validated superblock.
pub fn set_current_epoch(epoch: u64) {
    let normalized = if epoch == 0 { 1 } else { epoch };
    CURRENT_EPOCH.store(normalized, Ordering::Release);
}

/// Restores the last committed slot offset from boot recovery.
pub fn set_last_committed_slot(offset: u64) {
    LAST_COMMITTED_SLOT.store(offset, Ordering::Release);
}

/// Returns true if a commit is in progress.
pub fn commit_in_progress() -> bool {
    COMMIT_LOCK.is_locked()
}

// ─────────────────────────────────────────────────────────────────────────────
// Flags
// ─────────────────────────────────────────────────────────────────────────────

pub mod epoch_flags {
    pub const FORCE: u32 = 0x0001;
    pub const VERIFY_CHECKSUM: u32 = 0x0002;
    pub const COMPACT: u32 = 0x0004;
    pub const NO_ADVANCE: u32 = 0x0008;
    pub const VALID_MASK: u32 = FORCE | VERIFY_CHECKSUM | COMPACT | NO_ADVANCE;
}

// ─────────────────────────────────────────────────────────────────────────────
// Structs
// ─────────────────────────────────────────────────────────────────────────────

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct EpochCommitArgs {
    pub flags: u32,
    pub _pad: u32,
    pub epoch_id: u64,
    pub checksum: u64,
    pub hints: u64,
}

const _: () = assert!(core::mem::size_of::<EpochCommitArgs>() == 32);

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct EpochCommitResult {
    pub new_epoch: u64,
    pub sealed_epoch: u64,
    pub blobs_sealed: u64,
    pub bytes_sealed: u64,
    pub flags: u32,
    pub _pad: u32,
}

const _: () = assert!(core::mem::size_of::<EpochCommitResult>() == 40);

/// Epoch journal header (40 bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct EpochJournalHeader {
    pub magic: u32,
    pub version: u8,
    pub flags: u8,
    pub _pad: u16,
    pub epoch_id: u64,
    pub entry_count: u32,
    pub checksum: u64,
    pub _pad2: u32,
}

const _: () = assert!(core::mem::size_of::<EpochJournalHeader>() == EPOCH_HDR_SIZE);

/// Journal entry (40 bytes): sealed blob.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct EpochJournalEntry {
    pub blob_id: [u8; 32],
    pub size: u64,
}

const EPOCH_ENTRY_SIZE: usize = core::mem::size_of::<EpochJournalEntry>();

// ─────────────────────────────────────────────────────────────────────────────
// Epoch journal
// ─────────────────────────────────────────────────────────────────────────────

/// Derives the journal blob key for a given epoch.
pub(crate) fn journal_blob_id(epoch_id: u64) -> BlobId {
    let mut buf = [0u8; 21];
    let ep = epoch_id.to_le_bytes();
    let mut i = 0usize;
    while i < 8 {
        buf[i] = ep[i];
        i = i.wrapping_add(1);
    }
    buf[8] = b'E';
    buf[9] = b'P';
    buf[10] = b'O';
    buf[11] = b'C';
    buf[12] = b'H';
    buf[13] = b'_';
    buf[14] = b'J';
    buf[15] = b'O';
    buf[16] = b'U';
    buf[17] = b'R';
    buf[18] = b'N';
    buf[19] = b'A';
    buf[20] = b'L';
    BlobId::from_bytes_blake3(&buf)
}

/// Computes a simple checksum (XOR of sizes + epoch).
/// ARITH-02: wrapping_add.
fn compute_checksum(entries: &[EpochJournalEntry], epoch_id: u64) -> u64 {
    let mut cs = epoch_id;
    let mut i = 0usize;
    while i < entries.len() {
        cs = cs.wrapping_add(entries[i].size);
        i = i.wrapping_add(1);
    }
    cs
}

/// Loads an epoch journal from the cache.
/// OOM-02 / RECUR-01.
fn load_journal(epoch_id: u64) -> ExofsResult<Vec<EpochJournalEntry>> {
    let jid = journal_blob_id(epoch_id);
    let data = match BLOB_CACHE.get(&jid) {
        Some(d) => d,
        None => return Ok(Vec::new()),
    };
    if data.len() < EPOCH_HDR_SIZE {
        return Err(ExofsError::CorruptedStructure);
    }
    let magic = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
    if magic != EPOCH_MAGIC {
        return Err(ExofsError::InvalidMagic);
    }
    let count = u32::from_le_bytes([data[12], data[13], data[14], data[15]]) as usize;
    let avail = (data.len().saturating_sub(EPOCH_HDR_SIZE)) / EPOCH_ENTRY_SIZE;
    let n = count.min(avail).min(EPOCH_MAX_ENTRIES);
    let mut out: Vec<EpochJournalEntry> = Vec::new();
    out.try_reserve(n).map_err(|_| ExofsError::NoMemory)?;
    let mut i = 0usize;
    while i < n {
        let off = EPOCH_HDR_SIZE.saturating_add(i.saturating_mul(EPOCH_ENTRY_SIZE));
        let mut e = EpochJournalEntry::default();
        copy_kernel_bytes_to_struct(&mut e, &data[off..off + EPOCH_ENTRY_SIZE])?;
        out.push(e);
        i = i.wrapping_add(1);
    }
    Ok(out)
}

/// Serializes and saves the journal.
/// OOM-02 / RECUR-01.
fn save_journal(epoch_id: u64, entries: &[EpochJournalEntry], flags: u8) -> ExofsResult<BlobId> {
    let n = entries.len().min(EPOCH_MAX_ENTRIES);
    let total = EPOCH_HDR_SIZE.saturating_add(n.saturating_mul(EPOCH_ENTRY_SIZE));
    let mut buf: Vec<u8> = Vec::new();
    buf.try_reserve(total).map_err(|_| ExofsError::NoMemory)?;
    let magic = EPOCH_MAGIC.to_le_bytes();
    let mut i = 0usize;
    while i < 4 {
        buf.push(magic[i]);
        i = i.wrapping_add(1);
    }
    buf.push(EPOCH_VERSION);
    buf.push(flags);
    buf.push(0);
    buf.push(0); // _pad
    let ep = epoch_id.to_le_bytes();
    let mut i = 0usize;
    while i < 8 {
        buf.push(ep[i]);
        i = i.wrapping_add(1);
    }
    let cnt = (n as u32).to_le_bytes();
    let mut i = 0usize;
    while i < 4 {
        buf.push(cnt[i]);
        i = i.wrapping_add(1);
    }
    let cs = compute_checksum(entries, epoch_id).to_le_bytes();
    let mut i = 0usize;
    while i < 8 {
        buf.push(cs[i]);
        i = i.wrapping_add(1);
    }
    buf.push(0);
    buf.push(0);
    buf.push(0);
    buf.push(0); // _pad2
    let mut i = 0usize;
    while i < n {
        let src = kernel_struct_to_bytes::<_, EPOCH_ENTRY_SIZE>(&entries[i]);
        let mut j = 0usize;
        while j < EPOCH_ENTRY_SIZE {
            buf.push(src[j]);
            j = j.wrapping_add(1);
        }
        i = i.wrapping_add(1);
    }
    let jid = journal_blob_id(epoch_id);
    BLOB_CACHE
        .insert(jid, buf.to_vec())
        .map_err(|_| ExofsError::NoSpace)?;
    if crate::fs::exofs::storage::virtio_adapter::has_global_disk() {
        if super::object_store::persist_blob_data_if_disk(jid, &buf, true)? {
            let _ = BLOB_CACHE.mark_clean(&jid);
        }
    }
    Ok(jid)
}

// ─────────────────────────────────────────────────────────────────────────────
// Commit logic
// ─────────────────────────────────────────────────────────────────────────────

/// Everything one commit saves, frozen at one instant.
struct SaveSet {
    /// Blobs without a name any more, to remove from the disk.
    removals: Vec<BlobId>,
    /// Changed blobs, and their registrations in the same order.
    blobs: Vec<BlobSnapshot>,
    tickets: WriteTickets,
}

impl SaveSet {
    fn collect() -> ExofsResult<Self> {
        // Taken before the content is frozen: the directory that lost the name was
        // changed first, so it is part of what is frozen just below.
        let mut requested = blob_names::take_requested_removals();
        blob_names::remember_waiting(&mut requested);
        attributes::save_with_the_rest();
        let frozen = BLOB_CACHE.snapshot_dirty(WriteTickets::register);
        let (blobs, tickets) = match frozen {
            Ok(frozen) => frozen,
            Err(e) => {
                requested.into_iter().for_each(blob_names::request_removal);
                return Err(e);
            }
        };
        let removals = select_removals(requested, &blobs);
        Ok(Self {
            removals,
            blobs,
            tickets,
        })
    }

    fn write(&self, index: usize) -> BlobWrite<'_> {
        let blob = &self.blobs[index];
        BlobWrite {
            write_id: self.tickets.id(index),
            blob_id: blob.id(),
            version: blob.version(),
            data: blob,
        }
    }

    /// True for the list of names of a directory.
    fn is_list(&self, index: usize) -> bool {
        let mut prefix = [0u8; 6];
        self.blobs[index].read_into(0, &mut prefix);
        is_directory_list(&prefix)
    }

    /// Saves these blobs and removes `removals`, in one step.
    fn save_group(&self, group: &[usize], removals: &[BlobId]) -> ExofsResult<()> {
        let files = group.iter().any(|&i| !self.is_list(i));
        let mut writes = with_room(group.len())?;
        writes.extend(group.iter().map(|&i| self.write(i)));
        let outcomes = object_store::save_blobs(&writes, removals, files, true)?;
        for (write, outcome) in writes.iter().zip(outcomes) {
            // What changed since it was frozen keeps waiting for the next commit.
            if outcome == PublishOutcome::Published {
                BLOB_CACHE.mark_clean_if(&write.blob_id, write.version);
            }
        }
        Ok(())
    }

    /// Saves everything in one step or, when the disk is too full for that, as much
    /// as possible. `NoSpace` tells that something could not be saved.
    fn save(&self) -> ExofsResult<()> {
        if self.blobs.is_empty() && self.removals.is_empty() {
            return Ok(());
        }
        let mut all = with_room(self.blobs.len())?;
        all.extend(0..self.blobs.len());
        let result = match self.save_group(&all, &self.removals) {
            Err(ExofsError::NoSpace) => self.save_what_fits(),
            result => result,
        };
        if result.is_err() {
            // Asked again: a blob already removed is skipped by the next commit.
            self.removals.iter().copied().for_each(blob_names::request_removal);
        }
        result
    }

    /// Disk too full to hold the old and the new version of everything.
    ///
    /// The names come first, with the removals, because they free space and because a
    /// file without a name would be lost for good. A new file is listed empty until its
    /// content is saved. Then each file is saved on its own if it fits; otherwise its
    /// previous version stays intact.
    fn save_what_fits(&self) -> ExofsResult<()> {
        const EMPTY: &[u8] = &[];
        let mut files = with_room(self.blobs.len())?;
        let mut names = with_room(self.blobs.len())?;
        for (index, blob) in self.blobs.iter().enumerate() {
            if self.is_list(index) {
                names.push(self.write(index));
                continue;
            }
            files.push(index);
            if object_store::lookup_mapping(&blob.id())?.is_none() {
                // Version 0: older than any real content.
                names.push(BlobWrite {
                    data: &EMPTY,
                    version: 0,
                    ..self.write(index)
                });
            }
        }
        let mut result = object_store::save_blobs(&names, &self.removals, false, true);
        if matches!(result, Err(ExofsError::NoSpace)) && !self.removals.is_empty() {
            // Not a single block left for the lists: free the removed files first.
            let _ = object_store::save_blobs(&[], &self.removals, false, true)?;
            result = object_store::save_blobs(&names, &[], false, true);
        }
        let named = match result {
            Ok(outcomes) => {
                for (write, outcome) in names.iter().zip(outcomes) {
                    if write.version != 0 && outcome == PublishOutcome::Published {
                        BLOB_CACHE.mark_clean_if(&write.blob_id, write.version);
                    }
                }
                true
            }
            Err(ExofsError::NoSpace) => false,
            Err(e) => return Err(e),
        };
        drop(names);

        let mut complete = named;
        if !named {
            // Their names could not be saved: new files would never be found again.
            files.retain(|&i| {
                matches!(object_store::lookup_mapping(&self.blobs[i].id()), Ok(Some(_)))
            });
        }
        // Halves a group until each part fits, or until a single file does not.
        let mut start = 0usize;
        let mut len = files.len();
        while start < files.len() {
            len = len.min(files.len() - start);
            match self.save_group(&files[start..start + len], &[]) {
                Ok(()) => {
                    start += len;
                    len = len.saturating_mul(2);
                }
                Err(ExofsError::NoSpace) if len > 1 => len /= 2,
                Err(ExofsError::NoSpace) => {
                    complete = false;
                    start += 1;
                }
                Err(e) => return Err(e),
            }
        }
        if complete {
            Ok(())
        } else {
            Err(ExofsError::NoSpace)
        }
    }
}

/// Empty list with room for `len` elements (OOM-02).
fn with_room<T>(len: usize) -> ExofsResult<Vec<T>> {
    let mut list = Vec::new();
    list.try_reserve_exact(len)
        .map_err(|_| ExofsError::NoMemory)?;
    Ok(list)
}

/// Keeps the requested removals that are safe now, and asks again for the others.
fn select_removals(mut candidates: Vec<BlobId>, blobs: &[BlobSnapshot]) -> Vec<BlobId> {
    let frozen = |id: &BlobId| blobs.binary_search_by_key(id, |b| b.id()).ok().map(|i| &blobs[i]);
    candidates.retain(|blob| {
        let saving = frozen(blob).is_some();
        // Never saved, or already removed: there is nothing to free.
        if !saving && !matches!(object_store::lookup_mapping(blob), Ok(Some(_))) {
            return false;
        }
        let wait = saving || blob_names::is_in_use(blob);
        if wait {
            blob_names::request_removal(*blob);
        }
        !wait
    });
    if candidates.is_empty() {
        return candidates;
    }
    // Names as they will be on disk after this commit: the lists being saved, and for
    // the others what is on disk already.
    let nameless = blob_names::without_name(&candidates, |id| match frozen(id) {
        Some(blob) => blob.to_vec().map(Some),
        None => object_store::load_blob_data_if_available(id),
    });
    match nameless {
        Ok(nameless) => nameless,
        Err(_) => {
            // A directory cannot be read: a name may be hiding there. Keep everything.
            candidates.into_iter().for_each(blob_names::request_removal);
            Vec::new()
        }
    }
}

fn flatten_root_pages(pages: &[Vec<u8>]) -> ExofsResult<Vec<u8>> {
    let total = pages.len().saturating_mul(EPOCH_ROOT_PAGE_SIZE);
    let mut out = Vec::new();
    out.try_reserve(total).map_err(|_| ExofsError::NoMemory)?;
    let mut i = 0usize;
    while i < pages.len() {
        out.extend_from_slice(&pages[i]);
        i = i.wrapping_add(1);
    }
    Ok(out)
}

/// True for the journal and the root of the last epochs, that the slots on the disk may refer to.
pub(crate) fn is_recent_record(blob: &BlobId) -> bool {
    let now = current_epoch();
    (now.saturating_sub(16)..=now.saturating_add(1)).any(|epoch| *blob == journal_blob_id(epoch) || *blob == epoch_root_blob_id(epoch))
}

pub(crate) fn epoch_root_blob_id(epoch_id: u64) -> BlobId {
    let mut buf = [0u8; 18];
    let ep = epoch_id.to_le_bytes();
    let mut i = 0usize;
    while i < 8 {
        buf[i] = ep[i];
        i = i.wrapping_add(1);
    }
    buf[8..18].copy_from_slice(b"EPOCH_ROOT");
    BlobId::from_bytes_blake3(&buf)
}

fn build_epoch_root(
    epoch_id: u64,
    entries: &[EpochJournalEntry],
) -> ExofsResult<EpochRootInMemory> {
    let mut root = EpochRootInMemory::new(EpochId(epoch_id));
    let mut i = 0usize;
    while i < entries.len() {
        let blob_id = BlobId(entries[i].blob_id);
        let object_id = object_id_from_blob_id(&blob_id);
        let disk_offset =
            super::object_store::mapping_disk_offset(&blob_id)?.unwrap_or(DiskOffset::ZERO);
        root.add_modified(object_id, disk_offset, EpochRootEntry::FLAG_MODIFIED)?;
        i = i.wrapping_add(1);
    }
    Ok(root)
}

/// Writes the epoch root. Its pages hold their own disk offsets, so they are built once
/// the blocks are known, and written only once.
fn save_epoch_root_blob(epoch_id: u64, root: &EpochRootInMemory) -> ExofsResult<BlobId> {
    let root_blob = epoch_root_blob_id(epoch_id);
    let mut pages = serialize_epoch_root_chain(root)?;
    let size = pages.len().saturating_mul(EPOCH_ROOT_PAGE_SIZE);
    let flat = object_store::persist_positioned_blob(root_blob, size, true, |base| {
        let mut offsets = Vec::new();
        offsets
            .try_reserve(pages.len())
            .map_err(|_| ExofsError::NoMemory)?;
        for i in 0..pages.len() as u64 {
            offsets.push(DiskOffset(
                base.0
                    .checked_add(i.saturating_mul(EPOCH_ROOT_PAGE_SIZE as u64))
                    .ok_or(ExofsError::OffsetOverflow)?,
            ));
        }
        rebuild_chain_offsets(&mut pages, &offsets)?;
        flatten_root_pages(&pages)
    })?;
    BLOB_CACHE
        .insert(root_blob, flat)
        .map_err(|_| ExofsError::NoSpace)?;
    Ok(root_blob)
}

fn next_epoch_slot() -> ExofsResult<(DiskOffset, DiskOffset)> {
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
    if next == slot_c && next != slot_a && super::object_store::is_slot_c_occupied() {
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
fn read_single_epoch_slot(offset: DiskOffset) -> SlotReadOutcome {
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
    let slot_c_offset = if super::object_store::is_slot_c_occupied() {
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
    // happens if the in-RAM free-extents list cannot grow (`object_store.rs`).
    // Even on `Err(NoMemory)`, the catalog entry has already been removed — only
    // its blocks cannot be recycled immediately. That is acceptable after an
    // already-durable commit (or during boot), which must not fail for this.
    let _ = super::object_store::OBJECT_STORE.free_lba(&jid);
    let _ = super::object_store::OBJECT_STORE.free_lba(&rid);
}

/// Frees the journal and root blobs referenced by `evicted_epoch_id` after
/// barrier 3 has durably overwritten its slot.
///
/// Invariant: an on-disk slot holding `epoch_id = E` references the blobs for
/// `E - 1`. We re-read all three slots (including the newly written slot) and
/// never free a blob epoch still protected by any valid slot or when any slot
/// cannot be read due to an I/O error.
fn free_evicted_epoch_blobs(evicted_epoch_id: Option<u64>) {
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

fn update_superblock_epoch_if_present(next_epoch: u64) -> ExofsResult<()> {
    if !virtio_adapter::has_global_disk() {
        return Ok(());
    }
    let disk_size = virtio_adapter::default_global_disk_size_bytes();
    if disk_size < superblock::MIN_DISK_SIZE {
        return Ok(());
    }
    let skip_mirror_end = super::object_store::is_sb_mirror_end_occupied();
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

fn commit_durable_epoch_if_disk(
    epoch_to_commit: u64,
    entries: &[EpochJournalEntry],
    flags: u32,
) -> ExofsResult<Option<u64>> {
    if !virtio_adapter::has_global_disk() || flags & epoch_flags::NO_ADVANCE != 0 {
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
        super::object_store::mapping_disk_offset(&root_blob)?.unwrap_or(DiskOffset::ZERO);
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

/// Executes the commit of an epoch.
pub(crate) fn do_commit(args: &EpochCommitArgs) -> ExofsResult<EpochCommitResult> {
    if args.flags & !epoch_flags::VALID_MASK != 0 {
        return Err(ExofsError::InvalidArgument);
    }
    let _guard = COMMIT_LOCK.try_lock().ok_or(ExofsError::CommitInProgress)?;
    let cur = current_epoch();
    if args.epoch_id != 0 && args.epoch_id != cur && args.flags & epoch_flags::FORCE == 0 {
        return Err(ExofsError::NoValidEpoch);
    }
    let sealed_epoch = if args.epoch_id != 0 {
        args.epoch_id
    } else {
        cur
    };
    let set = SaveSet::collect()?;
    let entries = journal_entries(&set.blobs)?;
    if args.flags & epoch_flags::VERIFY_CHECKSUM != 0
        && args.checksum != 0
        && compute_checksum(&entries, sealed_epoch) != args.checksum
    {
        set.removals.iter().copied().for_each(blob_names::request_removal);
        return Err(ExofsError::ChecksumMismatch);
    }
    if virtio_adapter::has_global_disk() {
        set.save()?;
    }
    drop(set);
    key_storage::persist_global_if_master_present()?;

    // The content is safe at this point. An epoch describes a limited number of
    // objects: a larger commit takes several consecutive epochs.
    let no_advance = args.flags & epoch_flags::NO_ADVANCE != 0;
    let mut epoch = sealed_epoch;
    let mut rest = entries.as_slice();
    loop {
        let limit = if no_advance { rest.len() } else { EPOCH_MAX_OBJECTS };
        let (part, next) = rest.split_at(rest.len().min(limit));
        save_journal(epoch, part, args.flags as u8)?;
        if no_advance {
            break;
        }
        epoch = match commit_durable_epoch_if_disk(epoch, part, args.flags)? {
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
    Ok(EpochCommitResult {
        new_epoch: epoch,
        sealed_epoch,
        blobs_sealed: entries.len() as u64,
        bytes_sealed: entries.iter().fold(0u64, |sum, e| sum.saturating_add(e.size)),
        flags: args.flags,
        _pad: 0,
    })
}

/// Journal entries describing what a commit saves.
fn journal_entries(blobs: &[BlobSnapshot]) -> ExofsResult<Vec<EpochJournalEntry>> {
    let mut out = Vec::new();
    out.try_reserve_exact(blobs.len())
        .map_err(|_| ExofsError::NoMemory)?;
    out.extend(blobs.iter().map(|blob| EpochJournalEntry {
        blob_id: blob.id().0,
        size: blob.len() as u64,
    }));
    Ok(out)
}

// ─────────────────────────────────────────────────────────────────────────────
// Internal API — writeback, sync, fsync, shutdown (no userspace validation)
// ─────────────────────────────────────────────────────────────────────────────

/// Kernel-internal commit of the current epoch (writeback/fsync/sync hot path).
///
/// FIX-EXOFS-CORE-1 (AUDIT-EXOFS §2): `commit_epoch` was only triggered on
/// unmount ⇒ writes reached disk as isolated raw blobs, without an
/// EpochRecord to validate/roll them back (no atomicity, recovery pointless).
/// This entry point triggers the full transactional commit (flush dirty
/// blobs -> journal -> EpochRoot -> EpochRecord + 3 NVMe barriers) via the
/// same `do_commit` as shutdown, on the hot path.
///
/// `CommitInProgress` is returned if a concurrent commit is already running. The
/// periodic writeback can ignore it: what is not saved yet stays marked. A caller that
/// promises something to the user (`sync`, `fsync`) must use `commit_and_wait`.
pub fn commit_current_epoch() -> ExofsResult<EpochCommitResult> {
    let args = EpochCommitArgs {
        flags: 0, // normal commit of the current epoch (no FORCE)
        _pad: 0,
        epoch_id: 0, // 0 = current epoch
        checksum: 0,
        hints: 0,
    };
    do_commit(&args)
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

// ─────────────────────────────────────────────────────────────────────────────
// Handler SYS_EXOFS_EPOCH_COMMIT (518)
// ─────────────────────────────────────────────────────────────────────────────

pub fn sys_exofs_epoch_commit(
    args_ptr: u64,
    result_ptr: u64,
    _a3: u64,
    _a4: u64,
    _a5: u64,
    cap_rights: u64,
) -> i64 {
    if args_ptr == 0 {
        return EFAULT;
    }
    // SAFETY: security invariant verified by the calling function's preconditions.
    let args = match unsafe { copy_struct_from_user::<EpochCommitArgs>(args_ptr) } {
        Ok(a) => a,
        Err(_) => return EFAULT,
    };
    // FIX-SEC-T0.4: epoch commit = global FS op -> EPOCH_COMMIT cap on the FS
    // root object (init admin cap, inherited by servers).
    let _ = cap_rights;
    if let Err(e) = super::captable::check_root(CapabilityType::ExoFsEpochCommit) {
        return e;
    }
    let res = match do_commit(&args) {
        Ok(r) => r,
        Err(e) => return exofs_err_to_errno(e),
    };
    if result_ptr != 0 {
        if let Err(e) = write_user_struct(result_ptr, &res) {
            return e;
        }
    }
    0i64
}

// ─────────────────────────────────────────────────────────────────────────────
// Additional helpers
// ─────────────────────────────────────────────────────────────────────────────

/// Returns the sealed journal of a previous epoch (read-only).
pub fn read_sealed_journal(epoch_id: u64) -> ExofsResult<Vec<EpochJournalEntry>> {
    load_journal(epoch_id)
}

/// Counts the sealed blobs in an epoch.
pub fn sealed_blob_count(epoch_id: u64) -> ExofsResult<usize> {
    let entries = load_journal(epoch_id)?;
    Ok(entries.len())
}

/// Returns the total sealed bytes in an epoch.
pub fn sealed_bytes(epoch_id: u64) -> ExofsResult<u64> {
    let entries = load_journal(epoch_id)?;
    let mut total = 0u64;
    let mut i = 0usize;
    while i < entries.len() {
        total = total.saturating_add(entries[i].size);
        i = i.wrapping_add(1);
    }
    Ok(total)
}

/// Forces advancing the epoch without a full commit (unsafe admin).
pub fn force_advance_epoch() -> u64 {
    let cur = CURRENT_EPOCH.fetch_add(1, Ordering::Release);
    cur.wrapping_add(1)
}

/// Resets the epoch to 1 (useful in tests).
pub fn reset_epoch_counter() {
    CURRENT_EPOCH.store(1, Ordering::Release);
    LAST_COMMITTED_SLOT.store(0, Ordering::Release);
}

/// Returns true if an epoch journal is present in the cache.
pub fn epoch_journal_exists(epoch_id: u64) -> bool {
    BLOB_CACHE.get(&journal_blob_id(epoch_id)).is_some()
}

/// Returns the checksum recorded in an epoch journal.
pub fn sealed_checksum(epoch_id: u64) -> ExofsResult<u64> {
    let jid = journal_blob_id(epoch_id);
    let data = BLOB_CACHE.get(&jid).ok_or(ExofsError::BlobNotFound)?;
    if data.len() < EPOCH_HDR_SIZE {
        return Err(ExofsError::CorruptedStructure);
    }
    Ok(u64::from_le_bytes([
        data[16], data[17], data[18], data[19], data[20], data[21], data[22], data[23],
    ]))
}

/// Verifies the consistency of an epoch journal (magic + recomputed checksum).
pub fn verify_epoch_journal(epoch_id: u64) -> ExofsResult<bool> {
    let jid = journal_blob_id(epoch_id);
    let data = BLOB_CACHE.get(&jid).ok_or(ExofsError::BlobNotFound)?;
    if data.len() < EPOCH_HDR_SIZE {
        return Err(ExofsError::CorruptedStructure);
    }
    let magic = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
    if magic != EPOCH_MAGIC {
        return Ok(false);
    }
    let stored_cs = u64::from_le_bytes([
        data[16], data[17], data[18], data[19], data[20], data[21], data[22], data[23],
    ]);
    let entries = load_journal(epoch_id)?;
    let computed = compute_checksum(&entries, epoch_id);
    Ok(stored_cs == computed)
}

// ─────────────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
use crate::fs::exofs::test_support::TestUnwrapExt;
#[cfg(test)]
mod tests {
    use super::*;

    /// A commit held by another task during `naps` waits of `commit_and_wait`.
    fn wait_for_a_long_commit(naps: u32, moving: bool) -> ExofsResult<EpochCommitResult> {
        let guard = COMMIT_LOCK.lock();
        let waiting = std::thread::spawn(commit_and_wait);
        for _ in 0..naps {
            std::thread::sleep(std::time::Duration::from_millis(4));
            if moving {
                object_store::maybe_yield_io();
            }
        }
        drop(guard);
        waiting.join().unwrap()
    }

    #[test]
    fn a_slow_commit_is_waited_for_as_long_as_it_moves() {
        // More than three times the longest wait without progress.
        let result = wait_for_a_long_commit(1_800, true);
        assert!(!matches!(result, Err(ExofsError::CommitInProgress)));
    }

    #[test]
    fn a_stuck_commit_is_not_waited_for_forever() {
        let result = wait_for_a_long_commit(1_800, false);
        assert!(matches!(result, Err(ExofsError::CommitInProgress)));
    }

    fn clean() {
        reset_epoch_counter();
    }

    #[test]
    fn test_epoch_commit_args_size() {
        assert_eq!(core::mem::size_of::<EpochCommitArgs>(), 32);
    }

    #[test]
    fn test_epoch_commit_result_size() {
        assert_eq!(core::mem::size_of::<EpochCommitResult>(), 40);
    }

    #[test]
    fn test_epoch_journal_header_size() {
        assert_eq!(core::mem::size_of::<EpochJournalHeader>(), EPOCH_HDR_SIZE);
    }

    #[test]
    fn test_initial_epoch_is_one() {
        clean();
        assert_eq!(current_epoch(), 1);
    }

    #[test]
    fn test_commit_idle_initially() {
        assert!(!commit_in_progress());
    }

    #[test]
    fn test_commit_advances_epoch() {
        clean();
        let args = EpochCommitArgs {
            flags: 0,
            _pad: 0,
            epoch_id: 1,
            checksum: 0,
            hints: 0,
        };
        let res = do_commit(&args).test_unwrap();
        assert_eq!(res.sealed_epoch, 1);
        assert_eq!(res.new_epoch, 2);
    }

    #[test]
    fn test_commit_no_advance() {
        clean();
        let args = EpochCommitArgs {
            flags: epoch_flags::NO_ADVANCE,
            _pad: 0,
            epoch_id: 1,
            checksum: 0,
            hints: 0,
        };
        let res = do_commit(&args).test_unwrap();
        assert_eq!(res.new_epoch, res.sealed_epoch);
    }

    #[test]
    fn test_commit_wrong_epoch_no_force() {
        clean();
        let args = EpochCommitArgs {
            flags: 0,
            _pad: 0,
            epoch_id: 99,
            checksum: 0,
            hints: 0,
        };
        assert!(matches!(do_commit(&args), Err(ExofsError::NoValidEpoch)));
    }

    #[test]
    fn test_commit_wrong_epoch_with_force() {
        clean();
        let args = EpochCommitArgs {
            flags: epoch_flags::FORCE,
            _pad: 0,
            epoch_id: 99,
            checksum: 0,
            hints: 0,
        };
        let r = do_commit(&args);
        match r {
            Ok(_) | Err(ExofsError::GcQueueFull) => {}
            Err(e) => panic!("unexpected {:?}", e),
        }
    }

    #[test]
    fn test_commit_invalid_flags() {
        let args = EpochCommitArgs {
            flags: 0xDEAD,
            _pad: 0,
            epoch_id: 0,
            checksum: 0,
            hints: 0,
        };
        assert!(matches!(do_commit(&args), Err(ExofsError::InvalidArgument)));
    }

    #[test]
    fn test_sys_null_args() {
        assert_eq!(sys_exofs_epoch_commit(0, 0, 0, 0, 0, 0), EFAULT);
    }

    #[test]
    fn test_force_advance() {
        clean();
        let e = force_advance_epoch();
        assert!(e >= 2);
    }

    #[test]
    fn test_epoch_journal_not_exists_initially() {
        assert!(!epoch_journal_exists(0xFFFF_FFFF));
    }
}
