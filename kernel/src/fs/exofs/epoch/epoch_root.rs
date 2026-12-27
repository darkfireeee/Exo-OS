// kernel/src/fs/exofs/epoch/epoch_root.rs
//
// =============================================================================
// EpochRoot — list of objects modified in an Epoch (variable, multi-page)
// Ring 0 · no_std · Exo-OS
// =============================================================================
//
// RULE CHAIN-01 : Every chained page verifies its own magic + checksum BEFORE reading.
// RULE EPOCH-07 : magic 0x45504F43 ("EPOC") in every chained page.
// RULE OOM-02   : try_reserve(1)? before push().
// RULE ARITH-02 : checked_add/saturating_add for all arithmetic.
// RULE RECUR-01 : strictly iterative traversal (no recursion).

#[cfg(test)]
use crate::fs::exofs::core::EPOCH_ROOT_MAGIC;
#[cfg(test)]
use crate::fs::exofs::core::blake3_hash;
use core::fmt;
use core::mem::size_of;

use alloc::vec::Vec;

use crate::fs::exofs::core::flags::EpochFlags;
use crate::fs::exofs::core::{
    DiskOffset, EpochId, ExofsError, ExofsResult, ObjectId, EPOCH_MAX_OBJECTS,
};

// =============================================================================
// EpochRootPageHeader — header of each chained page (on-disk)
// =============================================================================

/// Header of each EpochRoot page (on-disk).
///
/// Each page contains: header + list of EpochRootEntry + trailing checksum.
/// RULE ONDISK-01: #[repr(C, packed)] + plain types only.
#[derive(Copy, Clone)]
#[repr(C, packed)]
pub struct EpochRootPageHeader {
    /// EPOC magic: 0x45504F43.
    pub magic: u32,
    /// Page format version.
    pub version: u16,
    /// Epoch flags.
    pub flags: u16,
    /// Epoch identifier.
    pub epoch_id: u64,
    /// Number of entries in this page.
    pub entry_count: u32,
    /// Index of this page in the chain (0-based).
    pub page_index: u32,
    /// Offset of the next page (0 = end of chain).
    pub next_page: u64,
    /// Blake3 checksum of this page (header + entries).
    pub checksum: [u8; 32],
}

const _: () = assert!(
    size_of::<EpochRootPageHeader>() == 64,
    "EpochRootPageHeader doit etre 64 octets"
);

// =============================================================================
// EpochRootEntry — a modified or deleted object in the epoch (on-disk)
// =============================================================================

/// Entry for an object in the EpochRoot.
/// RULE ONDISK-01: #[repr(C, packed)], plain types only.
#[derive(Copy, Clone, Debug)]
#[repr(C, packed)]
pub struct EpochRootEntry {
    /// ObjectId of the modified object.
    pub object_id: [u8; 32],
    /// Disk offset of its new version.
    pub disk_offset: u64,
    /// Flags (bit 0 = deleted, bit 1 = created, bit 2 = modified, bit 3 = meta).
    pub entry_flags: u8,
    /// _pad for alignment.
    pub _pad: [u8; 7],
}

const _: () = assert!(
    size_of::<EpochRootEntry>() == 48,
    "EpochRootEntry doit etre 48 octets"
);

impl EpochRootEntry {
    pub const FLAG_MODIFIED: u8 = 1 << 2;

    /// Builds an entry from its components.
    pub fn new(object_id: ObjectId, disk_offset: DiskOffset, entry_flags: u8) -> Self {
        Self {
            object_id: object_id.0,
            disk_offset: disk_offset.0,
            entry_flags,
            _pad: [0u8; 7],
        }
    }
}

impl fmt::Debug for EpochRootPageHeader {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // SAFETY: magic is packed u32, read via copy.
        let magic = self.magic;
        let epoch_id = self.epoch_id;
        let entry_count = self.entry_count;
        let page_index = self.page_index;
        write!(
            f,
            "EpochRootPageHeader{{ magic={:#010x} epoch={} idx={} entries={} }}",
            magic, epoch_id, page_index, entry_count,
        )
    }
}

// =============================================================================
// EpochRootInMemory — accumulates modifications before writing
// =============================================================================

/// In-memory EpochRoot — accumulates entries for the current epoch.
pub struct EpochRootInMemory {
    /// Current epoch identifier.
    pub epoch_id: EpochId,
    /// Epoch flags.
    pub flags: EpochFlags,
    /// Objects modified or created in this epoch.
    pub modified_objects: Vec<EpochRootEntry>,
    /// Objects deleted in this epoch (stored separately for fast GC access).
    pub deleted_objects: Vec<ObjectId>,
}

impl EpochRootInMemory {
    /// Creates an empty EpochRoot for the given epoch.
    pub fn new(epoch_id: EpochId) -> Self {
        Self {
            epoch_id,
            flags: EpochFlags::default(),
            modified_objects: Vec::new(),
            deleted_objects: Vec::new(),
        }
    }

    // ── Adding entries ──────────────────────────────────────────────────────

    /// Adds a modified/created object.
    ///
    /// RULE OOM-02: try_reserve(1)? before push().
    /// RULE EPOCH-05: EPOCH_MAX_OBJECTS limit.
    pub fn add_modified(
        &mut self,
        object_id: ObjectId,
        disk_offset: DiskOffset,
        entry_flags: u8,
    ) -> ExofsResult<()> {
        if self.total_entries() >= EPOCH_MAX_OBJECTS {
            return Err(ExofsError::EpochFull);
        }
        self.modified_objects
            .try_reserve(1)
            .map_err(|_| ExofsError::NoMemory)?;
        self.modified_objects
            .push(EpochRootEntry::new(object_id, disk_offset, entry_flags));
        Ok(())
    }

    // ── Metrics ─────────────────────────────────────────────────────────────

    /// Total number of entries (modified + deleted).
    #[inline]
    pub fn total_entries(&self) -> usize {
        self.modified_objects.len() + self.deleted_objects.len()
    }
}

// =============================================================================
// Verification of an EpochRoot page read from disk
// =============================================================================

/// Verifies an EpochRoot page read from disk.
///
/// RULE CHAIN-01 : magic verified FIRST, then checksum.
/// RULE V-08/V-13: magic → checksum → payload, never the reverse.
#[cfg(test)]
pub fn verify_epoch_root_page(page_data: &[u8]) -> ExofsResult<()> {
    if page_data.len() < size_of::<EpochRootPageHeader>() {
        return Err(ExofsError::CorruptedStructure);
    }
    // RULE V-08: magic FIRST.
    let magic = u32::from_le_bytes([page_data[0], page_data[1], page_data[2], page_data[3]]);
    if magic != EPOCH_ROOT_MAGIC {
        return Err(ExofsError::InvalidMagic);
    }
    // RULE V-13: checksum next.
    let body_len = page_data.len().saturating_sub(32);
    let expected = blake3_hash(&page_data[..body_len]);
    let stored = &page_data[body_len..];
    if stored.len() != 32 {
        return Err(ExofsError::CorruptedStructure);
    }
    // RULE SEC-08: constant-time comparison.
    let mut acc: u8 = 0;
    for i in 0..32 {
        acc |= expected[i] ^ stored[i];
    }
    if acc != 0 {
        return Err(ExofsError::ChecksumMismatch);
    }
    Ok(())
}
