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

use core::fmt;
use core::mem::size_of;

use alloc::vec::Vec;

use crate::fs::exofs::core::flags::EpochFlags;
use crate::fs::exofs::core::{
    blake3_hash, DiskOffset, EpochId, ExofsError, ExofsResult, ObjectId, EPOCH_MAX_OBJECTS,
    EPOCH_ROOT_MAGIC,
};
use crate::fs::exofs::epoch::epoch_delta::{DeltaOpKind, EpochDelta};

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
    pub const FLAG_DELETED: u8 = 1 << 0;
    pub const FLAG_CREATED: u8 = 1 << 1;
    pub const FLAG_MODIFIED: u8 = 1 << 2;
    pub const FLAG_META: u8 = 1 << 3;

    /// Returns true if this entry is a deletion.
    #[inline]
    pub fn is_deleted(self) -> bool {
        self.entry_flags & Self::FLAG_DELETED != 0
    }

    /// Returns true if this entry is a creation.
    #[inline]
    pub fn is_created(self) -> bool {
        self.entry_flags & Self::FLAG_CREATED != 0
    }

    /// Returns true if this entry is a data modification.
    #[inline]
    pub fn is_modified(self) -> bool {
        self.entry_flags & Self::FLAG_MODIFIED != 0
    }

    /// Returns true if this entry is a metadata update.
    #[inline]
    pub fn is_meta(self) -> bool {
        self.entry_flags & Self::FLAG_META != 0
    }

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

    /// Adds a deleted object.
    ///
    /// RULE OOM-02: try_reserve(1)? before push().
    pub fn add_deleted(&mut self, object_id: ObjectId) -> ExofsResult<()> {
        if self.total_entries() >= EPOCH_MAX_OBJECTS {
            return Err(ExofsError::EpochFull);
        }
        self.deleted_objects
            .try_reserve(1)
            .map_err(|_| ExofsError::NoMemory)?;
        self.deleted_objects.push(object_id);
        self.flags.set(EpochFlags::HAS_DELETIONS);
        Ok(())
    }

    /// Integrates entries from an EpochDelta into this EpochRoot.
    ///
    /// RULE RECUR-01: iterative loop.
    pub fn add_from_delta(&mut self, delta: &EpochDelta) -> ExofsResult<()> {
        let additions = delta.entries.len();
        if self
            .total_entries()
            .checked_add(additions)
            .map(|t| t > EPOCH_MAX_OBJECTS)
            .unwrap_or(true)
        {
            return Err(ExofsError::EpochFull);
        }
        for entry in &delta.entries {
            match entry.op {
                DeltaOpKind::Delete => {
                    self.add_deleted(entry.object_id)?;
                }
                DeltaOpKind::Create => {
                    self.add_modified(
                        entry.object_id,
                        entry.disk_offset,
                        EpochRootEntry::FLAG_CREATED,
                    )?;
                }
                DeltaOpKind::CowWrite => {
                    self.add_modified(
                        entry.object_id,
                        entry.disk_offset,
                        EpochRootEntry::FLAG_MODIFIED,
                    )?;
                }
                DeltaOpKind::MetaUpdate => {
                    self.add_modified(
                        entry.object_id,
                        entry.disk_offset,
                        EpochRootEntry::FLAG_META,
                    )?;
                }
                DeltaOpKind::DedupAlias => {
                    self.add_modified(
                        entry.object_id,
                        entry.disk_offset,
                        EpochRootEntry::FLAG_MODIFIED,
                    )?;
                }
            }
        }
        Ok(())
    }

    // ── Lookup ──────────────────────────────────────────────────────────────

    /// Searches for a modified entry by ObjectId.
    ///
    /// RULE RECUR-01: iterative linear search.
    pub fn find_modified(&self, oid: &ObjectId) -> Option<&EpochRootEntry> {
        for entry in &self.modified_objects {
            if &entry.object_id == &oid.0 {
                return Some(entry);
            }
        }
        None
    }

    /// True if the ObjectId was deleted in this epoch.
    pub fn is_deleted(&self, oid: &ObjectId) -> bool {
        for del in &self.deleted_objects {
            if del.0 == oid.0 {
                return true;
            }
        }
        false
    }

    /// True if the ObjectId is present in this epoch (modified or deleted).
    #[inline]
    pub fn contains(&self, oid: &ObjectId) -> bool {
        self.find_modified(oid).is_some() || self.is_deleted(oid)
    }

    // ── Metrics ─────────────────────────────────────────────────────────────

    /// Total number of entries (modified + deleted).
    #[inline]
    pub fn total_entries(&self) -> usize {
        self.modified_objects.len() + self.deleted_objects.len()
    }

    /// Returns true if the epoch is full (>= EPOCH_MAX_OBJECTS).
    #[inline]
    pub fn is_full(&self) -> bool {
        self.total_entries() >= EPOCH_MAX_OBJECTS
    }

    /// Returns statistics for this EpochRoot.
    pub fn stats(&self) -> EpochRootStats {
        let mut created = 0u32;
        let mut modified = 0u32;
        let mut meta = 0u32;
        for e in &self.modified_objects {
            if e.is_created() {
                created += 1;
            }
            if e.is_modified() {
                modified += 1;
            }
            if e.is_meta() {
                meta += 1;
            }
        }
        EpochRootStats {
            epoch_id: self.epoch_id,
            modified_count: self.modified_objects.len() as u32,
            deleted_count: self.deleted_objects.len() as u32,
            created_count: created,
            data_edits: modified,
            meta_edits: meta,
            fill_pct: (self.total_entries() as u64)
                .saturating_mul(100)
                .checked_div(EPOCH_MAX_OBJECTS as u64)
                .unwrap_or(0),
        }
    }
}

// =============================================================================
// EpochRootStats — metrics of an EpochRoot
// =============================================================================

/// Statistics of an in-memory EpochRoot.
#[derive(Copy, Clone, Debug)]
pub struct EpochRootStats {
    pub epoch_id: EpochId,
    pub modified_count: u32,
    pub deleted_count: u32,
    pub created_count: u32,
    pub data_edits: u32,
    pub meta_edits: u32,
    pub fill_pct: u64,
}

impl fmt::Display for EpochRootStats {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "EpochRoot[epoch={} mod={} del={} create={} data={} meta={} fill={}%]",
            self.epoch_id.0,
            self.modified_count,
            self.deleted_count,
            self.created_count,
            self.data_edits,
            self.meta_edits,
            self.fill_pct,
        )
    }
}

// =============================================================================
// EpochRootBuilder — builder pattern for EpochRoot construction
// =============================================================================

/// Builder to construct an EpochRootInMemory in a chained manner.
pub struct EpochRootBuilder {
    inner: EpochRootInMemory,
}

impl EpochRootBuilder {
    /// Instantiates the builder for the given epoch.
    pub fn new(epoch_id: EpochId) -> Self {
        Self {
            inner: EpochRootInMemory::new(epoch_id),
        }
    }

    /// Sets the epoch flags.
    pub fn with_flags(mut self, flags: EpochFlags) -> Self {
        self.inner.flags = flags;
        self
    }

    /// Adds a modified object.
    pub fn add_modified(
        mut self,
        oid: ObjectId,
        disk_offset: DiskOffset,
        flags: u8,
    ) -> ExofsResult<Self> {
        self.inner.add_modified(oid, disk_offset, flags)?;
        Ok(self)
    }

    /// Adds a deleted object.
    pub fn add_deleted(mut self, oid: ObjectId) -> ExofsResult<Self> {
        self.inner.add_deleted(oid)?;
        Ok(self)
    }

    /// Integrates a complete EpochDelta.
    pub fn from_delta(mut self, delta: &EpochDelta) -> ExofsResult<Self> {
        self.inner.add_from_delta(delta)?;
        Ok(self)
    }

    /// Finalizes and returns the EpochRootInMemory.
    pub fn build(self) -> EpochRootInMemory {
        self.inner
    }
}

// =============================================================================
// Verification of an EpochRoot page read from disk
// =============================================================================

/// Verifies an EpochRoot page read from disk.
///
/// RULE CHAIN-01 : magic verified FIRST, then checksum.
/// RULE V-08/V-13: magic → checksum → payload, never the reverse.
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

/// Reads the header of a validated EpochRoot page.
///
/// Precondition: `verify_epoch_root_page(page_data)` must have succeeded.
pub fn read_page_header(page_data: &[u8]) -> ExofsResult<EpochRootPageHeader> {
    if page_data.len() < size_of::<EpochRootPageHeader>() {
        return Err(ExofsError::CorruptedStructure);
    }
    // SAFETY: EpochRootPageHeader is #[repr(C, packed)], Copy, plain types.
    let hdr: EpochRootPageHeader =
        unsafe { core::ptr::read_unaligned(page_data.as_ptr() as *const EpochRootPageHeader) };
    Ok(hdr)
}

/// Returns the entries of a validated EpochRoot page.
///
/// RULE RECUR-01: iterative traversal.
pub fn read_page_entries(page_data: &[u8]) -> ExofsResult<Vec<EpochRootEntry>> {
    // Prior verification (RULE CHAIN-01).
    verify_epoch_root_page(page_data)?;
    let hdr = read_page_header(page_data)?;
    let entry_count = hdr.entry_count as usize;
    let entry_size = size_of::<EpochRootEntry>();
    let hdr_size = size_of::<EpochRootPageHeader>();
    let max_entries = page_data.len().saturating_sub(hdr_size + 32) / entry_size;
    if entry_count > max_entries {
        return Err(ExofsError::CorruptedStructure);
    }
    let mut result: Vec<EpochRootEntry> = Vec::new();
    result
        .try_reserve(entry_count)
        .map_err(|_| ExofsError::NoMemory)?;
    let mut offset = hdr_size;
    for _ in 0..entry_count {
        // SAFETY: EpochRootEntry is #[repr(C, packed)], size 48, Copy.
        let entry: EpochRootEntry = unsafe {
            core::ptr::read_unaligned(page_data[offset..].as_ptr() as *const EpochRootEntry)
        };
        result.push(entry);
        offset = offset.saturating_add(entry_size);
    }
    Ok(result)
}

// ─────────────────────────────────────────────────────────────────────────────
// EpochRootPageHeader — 80 bytes, header of each chained page
// ─────────────────────────────────────────────────────────────────────────────
