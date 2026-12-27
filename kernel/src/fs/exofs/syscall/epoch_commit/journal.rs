//! The journal and the root of an epoch.

use super::super::object_store;
use super::super::validation::kernel_struct_to_bytes;
use crate::fs::exofs::cache::blob_cache::{BlobSnapshot, BLOB_CACHE};
use crate::fs::exofs::core::types::{object_id_from_blob_id, BlobId};
use crate::fs::exofs::core::{DiskOffset, EpochId, ExofsError, ExofsResult};
use crate::fs::exofs::epoch::epoch_root::{EpochRootEntry, EpochRootInMemory};
use crate::fs::exofs::epoch::epoch_root_chain::{
    rebuild_chain_offsets, serialize_epoch_root_chain, EPOCH_ROOT_PAGE_SIZE,
};
use alloc::vec::Vec;

// ─────────────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
use crate::fs::exofs::test_support::TestUnwrapExt;
use super::commit::{
    EPOCH_ENTRY_SIZE, EPOCH_HDR_SIZE, EPOCH_MAGIC, EPOCH_MAX_ENTRIES, EPOCH_VERSION,
};
use super::state::current_epoch;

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

/// Journal entry (40 bytes): sealed blob.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct EpochJournalEntry {
    pub blob_id: [u8; 32],
    pub size: u64,
}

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
pub(super) fn compute_checksum(entries: &[EpochJournalEntry], epoch_id: u64) -> u64 {
    let mut cs = epoch_id;
    let mut i = 0usize;
    while i < entries.len() {
        cs = cs.wrapping_add(entries[i].size);
        i = i.wrapping_add(1);
    }
    cs
}

/// Serializes and saves the journal.
/// OOM-02 / RECUR-01.
pub(super) fn save_journal(epoch_id: u64, entries: &[EpochJournalEntry], flags: u8) -> ExofsResult<BlobId> {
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
        if super::super::object_store::persist_blob_data_if_disk(jid, &buf, true)? {
            let _ = BLOB_CACHE.mark_clean(&jid);
        }
    }
    Ok(jid)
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

pub(super) fn build_epoch_root(
    epoch_id: u64,
    entries: &[EpochJournalEntry],
) -> ExofsResult<EpochRootInMemory> {
    let mut root = EpochRootInMemory::new(EpochId(epoch_id));
    let mut i = 0usize;
    while i < entries.len() {
        let blob_id = BlobId(entries[i].blob_id);
        let object_id = object_id_from_blob_id(&blob_id);
        let disk_offset =
            super::super::object_store::mapping_disk_offset(&blob_id)?.unwrap_or(DiskOffset::ZERO);
        root.add_modified(object_id, disk_offset, EpochRootEntry::FLAG_MODIFIED)?;
        i = i.wrapping_add(1);
    }
    Ok(root)
}

/// Writes the epoch root. Its pages hold their own disk offsets, so they are built once
/// the blocks are known, and written only once.
pub(super) fn save_epoch_root_blob(epoch_id: u64, root: &EpochRootInMemory) -> ExofsResult<BlobId> {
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

/// Journal entries describing what a commit saves.
pub(super) fn journal_entries(blobs: &[BlobSnapshot]) -> ExofsResult<Vec<EpochJournalEntry>> {
    let mut out = Vec::new();
    out.try_reserve_exact(blobs.len())
        .map_err(|_| ExofsError::NoMemory)?;
    out.extend(blobs.iter().map(|blob| EpochJournalEntry {
        blob_id: blob.id().0,
        size: blob.len() as u64,
    }));
    Ok(out)
}

/// Returns true if an epoch journal is present in the cache.
#[cfg(test)]
pub fn epoch_journal_exists(epoch_id: u64) -> bool {
    BLOB_CACHE.get(&journal_blob_id(epoch_id)).is_some()
}
