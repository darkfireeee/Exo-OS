// kernel/src/fs/exofs/epoch/epoch_delta.rs
//
// =============================================================================
// Epoch Delta — ordered list of mutations for an epoch
// Ring 0 · no_std · Exo-OS
// =============================================================================
//
// EpochDelta is the in-memory application view of an epoch's modifications.
// It is built BEFORE serialization into EpochRoot and serves as the single
// source of truth for the commit.
//
// RULE EPOCH-05 : If delta.len() >= EPOCH_MAX_OBJECTS → early commit.
// RULE OOM-02   : try_reserve(1)? before push().
// RULE ARITH-02 : checked_add/saturating_* for all arithmetic.
// RULE RECUR-01 : strictly iterative traversal.

use core::fmt;

use alloc::vec::Vec;

use crate::fs::exofs::core::flags::ObjectFlags;
use crate::fs::exofs::core::{
    BlobId, DiskOffset, EpochId, ExofsError, ExofsResult, ObjectId, EPOCH_MAX_OBJECTS,
};

// =============================================================================
// DeltaOpKind — mutation type
// =============================================================================

/// Type of mutation in the epoch delta.
#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
pub enum DeltaOpKind {
    /// Creation of a new object.
    Create = 0,
    /// New version of a Class2 object (CoW).
    CowWrite = 1,
    /// Metadata-only update (permissions, flags...).
    MetaUpdate = 2,
    /// Deduplication alias (points to an existing blob).
    DedupAlias = 3,
    /// Definitive logical deletion.
    Delete = 4,
}

impl DeltaOpKind {
    /// True if this operation modifies data (not metadata-only).
    #[inline]
    pub fn modifies_data(self) -> bool {
        matches!(self, Self::Create | Self::CowWrite | Self::DedupAlias)
    }

    /// True if this operation is a deletion.
    #[inline]
    pub fn is_delete(self) -> bool {
        self == Self::Delete
    }
}

impl fmt::Display for DeltaOpKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Create => write!(f, "CREATE"),
            Self::CowWrite => write!(f, "COW"),
            Self::MetaUpdate => write!(f, "META"),
            Self::DedupAlias => write!(f, "DEDUP"),
            Self::Delete => write!(f, "DELETE"),
        }
    }
}

// =============================================================================
// DeltaEntry — an entry in the delta
// =============================================================================

/// An entry in an epoch's delta.
#[derive(Clone, Debug)]
pub struct DeltaEntry {
    /// Affected ObjectId.
    pub object_id: ObjectId,
    /// Operation type.
    pub op: DeltaOpKind,
    /// Disk offset of the new version (0 if Delete).
    pub disk_offset: DiskOffset,
    /// BlobId if the object has content (None if Delete or MetaUpdate).
    pub blob_id: Option<BlobId>,
    /// Object flags after this operation.
    pub flags: ObjectFlags,
    /// Blob size in bytes (0 if Delete or MetaUpdate).
    pub size_bytes: u64,
}

impl DeltaEntry {
    /// Creates a Create entry.
    pub fn new_create(
        object_id: ObjectId,
        disk_offset: DiskOffset,
        blob_id: BlobId,
        flags: ObjectFlags,
        size_bytes: u64,
    ) -> Self {
        Self {
            object_id,
            op: DeltaOpKind::Create,
            disk_offset,
            blob_id: Some(blob_id),
            flags,
            size_bytes,
        }
    }

    /// Creates a Delete entry.
    pub fn new_delete(object_id: ObjectId) -> Self {
        Self {
            object_id,
            op: DeltaOpKind::Delete,
            disk_offset: DiskOffset(0),
            blob_id: None,
            flags: ObjectFlags::default(),
            size_bytes: 0,
        }
    }

    /// Creates a CowWrite entry.
    pub fn new_cow_write(
        object_id: ObjectId,
        disk_offset: DiskOffset,
        blob_id: BlobId,
        flags: ObjectFlags,
        size_bytes: u64,
    ) -> Self {
        Self {
            object_id,
            op: DeltaOpKind::CowWrite,
            disk_offset,
            blob_id: Some(blob_id),
            flags,
            size_bytes,
        }
    }

    /// Creates a MetaUpdate entry.
    pub fn new_meta_update(object_id: ObjectId, flags: ObjectFlags) -> Self {
        Self {
            object_id,
            op: DeltaOpKind::MetaUpdate,
            disk_offset: DiskOffset(0),
            blob_id: None,
            flags,
            size_bytes: 0,
        }
    }
}

impl fmt::Display for DeltaEntry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "DeltaEntry{{ op={} oid={:02x}{:02x}... offset={} size={} }}",
            self.op, self.object_id.0[0], self.object_id.0[1], self.disk_offset.0, self.size_bytes,
        )
    }
}

// =============================================================================
// DeltaSortOrder — sorting criteria
// =============================================================================

/// Sorting criterion for delta entries.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum DeltaSortOrder {
    /// Sort by ObjectId (lexicographical).
    ByObjectId,
    /// Sort by operation kind (Create < CowWrite < MetaUpdate < DedupAlias < Delete).
    ByOpKind,
    /// Sort by disk offset (optimal for sequential writes).
    ByDiskOffset,
}

// =============================================================================
// EpochDelta — operation accumulator
// =============================================================================

/// Mutation accumulator for the current epoch.
pub struct EpochDelta {
    /// Epoch to which this delta belongs.
    pub epoch_id: EpochId,
    /// Ordered list of entries.
    pub entries: Vec<DeltaEntry>,
    /// True if at least one deletion has been recorded.
    pub has_deletes: bool,
    /// True if there are creations.
    pub has_creates: bool,
    /// Total data bytes in this delta.
    pub total_bytes: u64,
}

impl EpochDelta {
    /// Creates an empty delta for the given epoch.
    pub fn new(epoch_id: EpochId) -> Self {
        Self {
            epoch_id,
            entries: Vec::new(),
            has_deletes: false,
            has_creates: false,
            total_bytes: 0,
        }
    }

    // ── Adding entries ─────────────────────────────────────────────────────

    /// Adds an entry to the delta.
    ///
    /// RULE OOM-02: try_reserve(1)? before push().
    /// RULE EPOCH-05: returns Err(EpochFull) if >= EPOCH_MAX_OBJECTS.
    pub fn push(&mut self, entry: DeltaEntry) -> ExofsResult<()> {
        if self.entries.len() >= EPOCH_MAX_OBJECTS {
            return Err(ExofsError::EpochFull);
        }
        self.entries
            .try_reserve(1)
            .map_err(|_| ExofsError::NoMemory)?;
        match entry.op {
            DeltaOpKind::Delete => {
                self.has_deletes = true;
            }
            DeltaOpKind::Create => {
                self.has_creates = true;
            }
            _ => {}
        }
        self.total_bytes = self.total_bytes.saturating_add(entry.size_bytes);
        self.entries.push(entry);
        Ok(())
    }

    /// Adds all entries from another delta into this one.
    ///
    /// RULE OOM-02: try_reserve(other.len()) before merge.
    /// Returns Err(EpochFull) if the result would exceed EPOCH_MAX_OBJECTS.
    pub fn merge_from(&mut self, other: &EpochDelta) -> ExofsResult<()> {
        let new_len = self
            .entries
            .len()
            .checked_add(other.entries.len())
            .ok_or(ExofsError::OffsetOverflow)?;
        if new_len > EPOCH_MAX_OBJECTS {
            return Err(ExofsError::EpochFull);
        }
        self.entries
            .try_reserve(other.entries.len())
            .map_err(|_| ExofsError::NoMemory)?;
        // RULE RECUR-01: iterative loop.
        for entry in &other.entries {
            match entry.op {
                DeltaOpKind::Delete => {
                    self.has_deletes = true;
                }
                DeltaOpKind::Create => {
                    self.has_creates = true;
                }
                _ => {}
            }
            self.total_bytes = self.total_bytes.saturating_add(entry.size_bytes);
            self.entries.push(entry.clone());
        }
        Ok(())
    }

    // ── Lookup ─────────────────────────────────────────────────────────────

    /// Searches for an entry by ObjectId.
    ///
    /// RULE RECUR-01: iterative linear search.
    pub fn find_object(&self, oid: &ObjectId) -> Option<&DeltaEntry> {
        for entry in &self.entries {
            if entry.object_id.0 == oid.0 {
                return Some(entry);
            }
        }
        None
    }

    /// True if the delta contains an entry for this ObjectId.
    #[inline]
    pub fn contains_object(&self, oid: &ObjectId) -> bool {
        self.find_object(oid).is_some()
    }

    /// True if the delta contains a deletion for this ObjectId.
    pub fn has_delete_for(&self, oid: &ObjectId) -> bool {
        for entry in &self.entries {
            if entry.object_id.0 == oid.0 && entry.op.is_delete() {
                return true;
            }
        }
        false
    }

    /// Iterates over deletions only.
    pub fn deletions(&self) -> impl Iterator<Item = &DeltaEntry> {
        self.entries.iter().filter(|e| e.op.is_delete())
    }

    /// Iterates over creations/modifications only.
    pub fn mutations(&self) -> impl Iterator<Item = &DeltaEntry> {
        self.entries.iter().filter(|e| !e.op.is_delete())
    }

    /// Counts entries by operation type.
    pub fn count_by_kind(&self) -> DeltaOpCounts {
        let mut c = DeltaOpCounts::default();
        for entry in &self.entries {
            match entry.op {
                DeltaOpKind::Create => c.creates += 1,
                DeltaOpKind::CowWrite => c.cow_writes += 1,
                DeltaOpKind::MetaUpdate => c.meta_updates += 1,
                DeltaOpKind::DedupAlias => c.dedup_aliases += 1,
                DeltaOpKind::Delete => c.deletes += 1,
            }
        }
        c
    }

    // ── Sorting ────────────────────────────────────────────────────────────

    /// Sorts entries according to the given criterion.
    ///
    /// RULE RECUR-01: internal sort_unstable (no user-level recursion).
    pub fn sort_by(&mut self, order: DeltaSortOrder) {
        match order {
            DeltaSortOrder::ByObjectId => {
                self.entries
                    .sort_unstable_by(|a, b| a.object_id.0.cmp(&b.object_id.0));
            }
            DeltaSortOrder::ByOpKind => {
                self.entries.sort_unstable_by_key(|e| e.op);
            }
            DeltaSortOrder::ByDiskOffset => {
                self.entries.sort_unstable_by_key(|e| e.disk_offset.0);
            }
        }
    }

    // ── Splitting ──────────────────────────────────────────────────────────

    /// Splits this delta in two if len() > max_entries.
    ///
    /// Returns `Some(second_half)` if a split occurred, `None` otherwise.
    /// RULE OOM-02: try_reserve before constructing the second half.
    pub fn split(&mut self, max_entries: usize) -> ExofsResult<Option<EpochDelta>> {
        if self.entries.len() <= max_entries {
            return Ok(None);
        }
        let tail = self.entries.split_off(max_entries);
        let mut other = EpochDelta::new(self.epoch_id);
        other
            .entries
            .try_reserve(tail.len())
            .map_err(|_| ExofsError::NoMemory)?;
        for entry in tail {
            match entry.op {
                DeltaOpKind::Delete => {
                    other.has_deletes = true;
                }
                DeltaOpKind::Create => {
                    other.has_creates = true;
                }
                _ => {}
            }
            other.total_bytes = other.total_bytes.saturating_add(entry.size_bytes);
            other.entries.push(entry);
        }
        // Recompute flags on the truncated self.
        self.has_deletes = self.entries.iter().any(|e| e.op.is_delete());
        self.has_creates = self.entries.iter().any(|e| e.op == DeltaOpKind::Create);
        self.total_bytes = self
            .entries
            .iter()
            .fold(0u64, |acc, e| acc.saturating_add(e.size_bytes));
        Ok(Some(other))
    }

    // ── Conflict detection ─────────────────────────────────────────────────

    /// True if this delta conflicts with another (same ObjectId = conflict).
    ///
    /// RULE RECUR-01: iterative double loop.
    pub fn has_conflict_with(&self, other: &EpochDelta) -> bool {
        for a in &self.entries {
            for b in &other.entries {
                if a.object_id.0 == b.object_id.0 {
                    return true;
                }
            }
        }
        false
    }

    // ── Stats ─────────────────────────────────────────────────────────────

    /// Returns the delta statistics.
    pub fn stats(&self) -> DeltaStats {
        DeltaStats {
            epoch_id: self.epoch_id,
            entry_count: self.entries.len() as u64,
            total_bytes: self.total_bytes,
            ops: self.count_by_kind(),
            fill_pct: (self.entries.len() as u64)
                .saturating_mul(100)
                .checked_div(EPOCH_MAX_OBJECTS as u64)
                .unwrap_or(0),
        }
    }

    // ── Simple accessors ──────────────────────────────────────────────────

    /// Number of entries in the delta.
    #[inline]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// True if the delta is empty.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// True if the delta is full.
    #[inline]
    pub fn is_full(&self) -> bool {
        self.entries.len() >= EPOCH_MAX_OBJECTS
    }

    /// True if the delta is at half capacity (→ preemptive commit recommended).
    #[inline]
    pub fn is_half_full(&self) -> bool {
        self.entries.len() >= EPOCH_MAX_OBJECTS / 2
    }
}

// =============================================================================
// DeltaOpCounts — counters per operation type
// =============================================================================

/// Counters of delta operations by type.
#[derive(Copy, Clone, Debug, Default)]
pub struct DeltaOpCounts {
    pub creates: usize,
    pub cow_writes: usize,
    pub meta_updates: usize,
    pub dedup_aliases: usize,
    pub deletes: usize,
}

impl DeltaOpCounts {
    /// Total operations (all categories).
    #[inline]
    pub fn total(&self) -> usize {
        self.creates
            .saturating_add(self.cow_writes)
            .saturating_add(self.meta_updates)
            .saturating_add(self.dedup_aliases)
            .saturating_add(self.deletes)
    }
}

impl fmt::Display for DeltaOpCounts {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "ops[create={} cow={} meta={} dedup={} del={}]",
            self.creates, self.cow_writes, self.meta_updates, self.dedup_aliases, self.deletes,
        )
    }
}

// =============================================================================
// DeltaStats — metrics snapshot
// =============================================================================

/// Delta statistics (non-atomic snapshot for diagnostics).
#[derive(Clone, Debug)]
pub struct DeltaStats {
    pub epoch_id: EpochId,
    pub entry_count: u64,
    pub total_bytes: u64,
    pub ops: DeltaOpCounts,
    /// Fill percentage (0..100).
    pub fill_pct: u64,
}

impl fmt::Display for DeltaStats {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "DeltaStats{{ epoch={} entries={} bytes={} fill={}% {} }}",
            self.epoch_id.0, self.entry_count, self.total_bytes, self.fill_pct, self.ops,
        )
    }
}
