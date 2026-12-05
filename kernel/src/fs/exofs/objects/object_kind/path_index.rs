// SPDX-License-Identifier: GPL-3.0
// ExoFS — object_kind/path_index.rs
// PathIndex — path index page (nodes of the ExoFS name tree).
//
// Rules:
//   LOBJ-01  : a PathIndex is ALWAYS Class2 (mutable, shared)
//   ONDISK-01: PathIndexEntryDisk #[repr(C, packed)]
//   OOM-02   : try_reserve before every push
//   ARITH-02 : checked_add / saturating_* everywhere
//   RECUR-01 : iterative only (loop-based binary search)

use alloc::vec::Vec;
use core::fmt;
use core::mem;

use crate::fs::exofs::core::object_kind::ObjectKind;
use crate::fs::exofs::core::{blake3_hash, EpochId, ExofsError, ExofsResult, ObjectId};

// ── Constants ───────────────────────────────────────────────────────────────────

/// Size of a PathIndex page (4096 bytes, aligned to virtual memory).
pub const PATH_INDEX_PAGE_SIZE: usize = 4096;

/// Magic of a PathIndex page: "PIDX".
pub const PATH_INDEX_MAGIC: u32 = 0x50494458;

/// Format version of PathIndexPageDisk.
pub const PATH_INDEX_VERSION: u8 = 1;

/// Maximum length of a path component name.
pub const PATH_NAME_MAX: usize = 255;

/// Maximum length stored in PathIndexEntryDisk (truncated for packed layout).
pub const PATH_NAME_STORE_LEN: usize = 128;

/// Maximum number of entries per PathIndex page.
pub const PATH_INDEX_MAX_ENTRIES: usize = 64;

// ── PathIndexEntryDisk ──────────────────────────────────────────────────────────

/// On-disk representation of a PathIndex entry (192 bytes, ONDISK-01).
///
/// Layout:
/// ```text
///   0..  7  hash         u64      — 64-bit FNV-1a of the name (fast sort)
///   8.. 39  object_id    [u8;32]  — target ObjectId
///  40.. 55  parent_id    [u8;16]  — parent ObjectId (16 B, truncated)
///  56.. 57  name_len     u16      — actual name length (≤ PATH_NAME_MAX)
///  58       kind         u8       — target ObjectKind
///  59       flags        u8       — entry flags
///  60..187  name         [u8;128] — truncated UTF-8 path component
/// 188..191  _pad         [u8;4]
/// ```
#[repr(C, packed)]
#[derive(Copy, Clone)]
pub struct PathIndexEntryDisk {
    pub hash: u64,
    pub object_id: [u8; 32],
    pub parent_id: [u8; 16],
    pub name_len: u16,
    pub kind: u8,
    pub flags: u8,
    pub name: [u8; PATH_NAME_STORE_LEN],
    pub _pad: [u8; 4],
}

const _: () = assert!(
    mem::size_of::<PathIndexEntryDisk>() == 192,
    "PathIndexEntryDisk doit être 192 octets (ONDISK-01)"
);

// ── Entry flags ────────────────────────────────────────────────────────────────

pub const PATH_ENTRY_FLAG_DELETED: u8 = 1 << 0; // Tombstone
pub const PATH_ENTRY_FLAG_OVERFLOW: u8 = 1 << 1; // Name > PATH_NAME_STORE_LEN
pub const PATH_ENTRY_FLAG_SYMLINK: u8 = 1 << 2; // Symbolic link
pub const PATH_ENTRY_FLAG_MOUNT: u8 = 1 << 3; // Mount point

// ── PathIndexPageDisk ────────────────────────────────────────────────────────────

/// On-disk header of a PathIndex page (64 bytes).
///
/// One page = 1 header + N entries, up to PATH_INDEX_PAGE_SIZE.
/// Entries start at byte 64.
#[repr(C, packed)]
#[derive(Copy, Clone)]
pub struct PathIndexPageHeader {
    /// Magic "PIDX".
    pub magic: u32,
    /// Format version.
    pub version: u8,
    /// Number of valid entries in this page.
    pub entry_count: u8,
    /// Page flags.
    pub flags: u16,
    /// ObjectId of the page (LogicalObject owning this PathIndex).
    pub page_id: [u8; 32],
    /// Last modification epoch.
    pub epoch_modify: u64,
    /// Page number (for multi-page PathIndex).
    pub page_no: u32,
    /// Explicit padding to keep a 64-byte header.
    pub _pad: [u8; 4],
    /// Blake3 checksum of the first 56 bytes, truncated to 8 bytes.
    pub checksum: [u8; 8],
}

const _: () = assert!(
    mem::size_of::<PathIndexPageHeader>() == 64,
    "PathIndexPageHeader doit être 64 octets (ONDISK-01)"
);

impl PathIndexPageHeader {
    pub fn compute_checksum(&self) -> [u8; 8] {
        let raw: &[u8; 64] =
            // SAFETY: pointer derived from a slice whose length was verified.
            unsafe { &*(self as *const PathIndexPageHeader as *const [u8; 64]) };
        let full = blake3_hash(&raw[..56]);
        let mut out = [0u8; 8];
        out.copy_from_slice(&full[..8]);
        out
    }

    pub fn verify(&self) -> ExofsResult<()> {
        if { self.magic } != PATH_INDEX_MAGIC {
            return Err(ExofsError::Corrupt);
        }
        if { self.version } != PATH_INDEX_VERSION {
            return Err(ExofsError::IncompatibleVersion);
        }
        let computed = self.compute_checksum();
        if { self.checksum } != computed {
            return Err(ExofsError::Corrupt);
        }
        Ok(())
    }
}

// ── In-memory PathIndexEntry ───────────────────────────────────────────────────

/// In-memory PathIndex entry.
#[derive(Clone, Debug)]
pub struct PathIndexEntry {
    /// 64-bit FNV-1a hash of the name (cache for fast sorting).
    pub hash: u64,
    /// Target ObjectId.
    pub object_id: ObjectId,
    /// Parent directory ObjectId (first 16 bytes).
    pub parent_id: [u8; 16],
    /// Target kind.
    pub kind: ObjectKind,
    /// Component name (UTF-8, ≤ PATH_NAME_MAX).
    pub name: [u8; PATH_NAME_STORE_LEN],
    pub name_len: u16,
    /// Entry flags.
    pub flags: u8,
}

impl PathIndexEntry {
    // ── Constructor ───────────────────────────────────────────────────────────

    pub fn new(
        name: &[u8],
        object_id: ObjectId,
        parent_id: [u8; 16],
        kind: ObjectKind,
    ) -> ExofsResult<Self> {
        if name.is_empty() || name.len() > PATH_NAME_STORE_LEN {
            return Err(ExofsError::InvalidPathComponent);
        }
        let hash = fnv1a_hash_u64(name);
        let mut stored_name = [0u8; PATH_NAME_STORE_LEN];
        let copy_len = name.len().min(PATH_NAME_STORE_LEN);
        stored_name[..copy_len].copy_from_slice(&name[..copy_len]);
        let flags = if name.len() > PATH_NAME_STORE_LEN {
            PATH_ENTRY_FLAG_OVERFLOW
        } else {
            0
        };
        Ok(Self {
            hash,
            object_id,
            parent_id,
            kind,
            name: stored_name,
            name_len: name.len() as u16,
            flags,
        })
    }

    /// Reconstructs from on-disk.
    pub fn from_disk(d: &PathIndexEntryDisk) -> ExofsResult<Self> {
        let kind = ObjectKind::from_u8(d.kind).ok_or(ExofsError::InvalidObjectKind)?;
        if d.name_len == 0 || d.name_len as usize > PATH_NAME_STORE_LEN {
            return Err(ExofsError::Corrupt);
        }
        Ok(Self {
            hash: d.hash,
            object_id: ObjectId(d.object_id),
            parent_id: d.parent_id,
            kind,
            name: d.name,
            name_len: d.name_len,
            flags: d.flags,
        })
    }

    // ── Serialization ──────────────────────────────────────────────────────────

    pub fn to_disk(&self) -> PathIndexEntryDisk {
        PathIndexEntryDisk {
            hash: self.hash,
            object_id: self.object_id.0,
            parent_id: self.parent_id,
            name_len: self.name_len,
            kind: self.kind as u8,
            flags: self.flags,
            name: self.name,
            _pad: [0; 4],
        }
    }

    // ── Queries ────────────────────────────────────────────────────────────────

    #[inline]
    pub fn name_bytes(&self) -> &[u8] {
        let len = (self.name_len as usize).min(PATH_NAME_STORE_LEN);
        &self.name[..len]
    }

    #[inline]
    pub fn is_deleted(&self) -> bool {
        self.flags & PATH_ENTRY_FLAG_DELETED != 0
    }

    /// True if this entry is a mount point.
    #[inline]
    pub fn is_mount(&self) -> bool {
        self.flags & PATH_ENTRY_FLAG_MOUNT != 0
    }

    /// Hash comparison for binary search.
    #[inline]
    pub fn hash_cmp(&self, name: &[u8]) -> core::cmp::Ordering {
        let h = fnv1a_hash_u64(name);
        self.hash.cmp(&h)
    }
}

impl fmt::Display for PathIndexEntry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "PathIndexEntry {{ name: {:?}, kind: {:?}, deleted: {} }}",
            self.name_bytes(),
            self.kind,
            self.is_deleted(),
        )
    }
}

// ── In-memory PathIndexPage ────────────────────────────────────────────────────

/// In-memory path index page.
///
/// LOBJ-01: always associated with a Class2 LogicalObject.
pub struct PathIndexPage {
    /// ObjectId of the page.
    pub page_id: ObjectId,
    /// Last modification epoch.
    pub epoch_modify: EpochId,
    /// Page number.
    pub page_no: u32,
    /// Entries (sorted by hash for binary search).
    entries: Vec<PathIndexEntry>,
    /// Number of insertions since the last compaction.
    dirty_count: u32,
}

impl PathIndexPage {
    // ── Constructors ───────────────────────────────────────────────────────────

    pub fn new(page_id: ObjectId, page_no: u32, epoch: EpochId) -> Self {
        Self {
            page_id,
            epoch_modify: epoch,
            page_no,
            entries: Vec::new(),
            dirty_count: 0,
        }
    }

    /// Reconstructs from an on-disk header + entry slice.
    pub fn from_disk(
        header: &PathIndexPageHeader,
        entries: &[PathIndexEntryDisk],
    ) -> ExofsResult<Self> {
        header.verify()?;
        let count = header.entry_count as usize;
        if count > PATH_INDEX_MAX_ENTRIES {
            return Err(ExofsError::Overflow);
        }
        if entries.len() < count {
            return Err(ExofsError::Corrupt);
        }
        let mut page = Self::new(
            ObjectId(header.page_id),
            header.page_no,
            EpochId(header.epoch_modify),
        );
        page.entries
            .try_reserve(count)
            .map_err(|_| ExofsError::NoMemory)?;
        for d in entries[..count].iter() {
            let e = PathIndexEntry::from_disk(d)?;
            page.entries.push(e);
        }
        Ok(page)
    }

    // ── Serialization ──────────────────────────────────────────────────────────

    pub fn to_disk_header(&self) -> PathIndexPageHeader {
        let active = self.entries.iter().filter(|e| !e.is_deleted()).count();
        let mut h = PathIndexPageHeader {
            magic: PATH_INDEX_MAGIC,
            version: PATH_INDEX_VERSION,
            entry_count: active.min(255) as u8,
            flags: 0,
            page_id: self.page_id.0,
            epoch_modify: self.epoch_modify.0,
            page_no: self.page_no,
            _pad: [0; 4],
            checksum: [0; 8],
        };
        h.checksum = h.compute_checksum();
        h
    }

    pub fn to_disk_entries(&self) -> ExofsResult<Vec<PathIndexEntryDisk>> {
        let active: Vec<&PathIndexEntry> =
            self.entries.iter().filter(|e| !e.is_deleted()).collect();
        let mut out = Vec::new();
        out.try_reserve(active.len())
            .map_err(|_| ExofsError::NoMemory)?;
        for e in active {
            out.push(e.to_disk());
        }
        Ok(out)
    }

    // ── Operations ────────────────────────────────────────────────────────────

    /// Inserts a new entry (maintains hash order, OOM-02).
    pub fn insert(&mut self, entry: PathIndexEntry, now: EpochId) -> ExofsResult<()> {
        let active = self.entries.iter().filter(|e| !e.is_deleted()).count();
        if active >= PATH_INDEX_MAX_ENTRIES {
            return Err(ExofsError::NoSpace);
        }
        self.entries
            .try_reserve(1)
            .map_err(|_| ExofsError::NoMemory)?;
        self.entries.push(entry);
        // Iterative sort by hash (RECUR-01).
        self.entries.sort_unstable_by_key(|e| e.hash);
        self.epoch_modify = now;
        self.dirty_count = self.dirty_count.saturating_add(1);
        Ok(())
    }

    /// Looks up an entry by exact name (binary search on hash, RECUR-01).
    pub fn lookup(&self, name: &[u8]) -> Option<&PathIndexEntry> {
        let target_hash = fnv1a_hash_u64(name);
        // Binary search on hash (iterative).
        let mut lo = 0usize;
        let mut hi = self.entries.len();
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            match self.entries[mid].hash.cmp(&target_hash) {
                core::cmp::Ordering::Equal => {
                    // Possible collision → check exact name.
                    let e = &self.entries[mid];
                    if !e.is_deleted() && e.name_bytes() == name {
                        return Some(e);
                    }
                    // Local linear scan for hash collisions (RECUR-01).
                    let mut i = mid;
                    while i > 0 && self.entries[i - 1].hash == target_hash {
                        i -= 1;
                    }
                    while i < self.entries.len() && self.entries[i].hash == target_hash {
                        let e = &self.entries[i];
                        if !e.is_deleted() && e.name_bytes() == name {
                            return Some(e);
                        }
                        i += 1;
                    }
                    return None;
                }
                core::cmp::Ordering::Less => lo = mid + 1,
                core::cmp::Ordering::Greater => hi = mid,
            }
        }
        None
    }

    /// Removes an entry by name (tombstone).
    pub fn remove(&mut self, name: &[u8], now: EpochId) -> ExofsResult<()> {
        let target_hash = fnv1a_hash_u64(name);
        for entry in self.entries.iter_mut() {
            if entry.hash == target_hash && entry.name_bytes() == name && !entry.is_deleted() {
                entry.flags |= PATH_ENTRY_FLAG_DELETED;
                self.epoch_modify = now;
                self.dirty_count = self.dirty_count.saturating_add(1);
                return Ok(());
            }
        }
        Err(ExofsError::NotFound)
    }

    /// Number of active entries.
    pub fn len(&self) -> usize {
        self.entries.iter().filter(|e| !e.is_deleted()).count()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    // ── Validation ────────────────────────────────────────────────────────────

    pub fn validate(&self) -> ExofsResult<()> {
        for e in self.entries.iter() {
            if e.is_deleted() {
                continue;
            }
            if e.name_len == 0 || e.name_len as usize > PATH_NAME_STORE_LEN {
                return Err(ExofsError::Corrupt);
            }
        }
        Ok(())
    }
}

impl fmt::Display for PathIndexPage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "PathIndexPage {{ page_no: {}, entries: {}, epoch: {} }}",
            self.page_no,
            self.len(),
            self.epoch_modify.0,
        )
    }
}

impl fmt::Debug for PathIndexPage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

// ── 64-bit FNV-1a ─────────────────────────────────────────────────────────────

/// 64-bit FNV-1a hash of a component name (fast, non-cryptographic).
///
/// Used ONLY for sorting and fast lookup.
/// Identity verification uses ObjectId (cryptographic).
#[inline]
pub fn fnv1a_hash_u64(data: &[u8]) -> u64 {
    const FNV_OFFSET: u64 = 14695981039346656037;
    const FNV_PRIME: u64 = 1099511628211;
    let mut h = FNV_OFFSET;
    // RECUR-01: loop, not recursive.
    for &b in data.iter() {
        h ^= b as u64;
        h = h.wrapping_mul(FNV_PRIME);
    }
    h
}

// ── PathIndexStats ─────────────────────────────────────────────────────────────

/// Statistics for PathIndex pages.
#[derive(Default, Debug)]
pub struct PathIndexStats {
    pub total_pages: u64,
    pub total_entries: u64,
    pub tombstone_count: u64,
    pub overflow_count: u64,
    pub mount_points: u64,
}

impl PathIndexStats {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn record(&mut self, page: &PathIndexPage) {
        self.total_pages = self.total_pages.saturating_add(1);
        for e in page.entries.iter() {
            self.total_entries = self.total_entries.saturating_add(1);
            if e.is_deleted() {
                self.tombstone_count = self.tombstone_count.saturating_add(1);
            }
            if e.flags & PATH_ENTRY_FLAG_OVERFLOW != 0 {
                self.overflow_count = self.overflow_count.saturating_add(1);
            }
            if e.is_mount() {
                self.mount_points = self.mount_points.saturating_add(1);
            }
        }
    }
}

impl fmt::Display for PathIndexStats {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "PathIndexStats {{ pages: {}, entries: {}, tombstones: {}, \
             overflows: {}, mounts: {} }}",
            self.total_pages,
            self.total_entries,
            self.tombstone_count,
            self.overflow_count,
            self.mount_points,
        )
    }
}

// ── Tests ──────────────────────────────────────────────────────────────────────

#[cfg(test)]
use crate::fs::exofs::test_support::TestUnwrapExt;
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_entry_disk_size() {
        assert_eq!(mem::size_of::<PathIndexEntryDisk>(), 192);
    }

    #[test]
    fn test_header_disk_size() {
        assert_eq!(mem::size_of::<PathIndexPageHeader>(), 64);
    }

    #[test]
    fn test_fnv1a_deterministic() {
        let h1 = fnv1a_hash_u64(b"hello");
        let h2 = fnv1a_hash_u64(b"hello");
        assert_eq!(h1, h2);
        assert_ne!(fnv1a_hash_u64(b"hello"), fnv1a_hash_u64(b"world"));
    }

    #[test]
    fn test_insert_and_lookup() {
        let mut page = PathIndexPage::new(ObjectId([0; 32]), 0, EpochId(1));
        let entry = PathIndexEntry::new(b"myfile", ObjectId([1; 32]), [0u8; 16], ObjectKind::Blob)
            .test_unwrap();
        page.insert(entry, EpochId(2)).test_unwrap();
        assert!(page.lookup(b"myfile").is_some());
        assert!(page.lookup(b"other").is_none());
    }

    #[test]
    fn test_remove_sets_tombstone() {
        let mut page = PathIndexPage::new(ObjectId([0; 32]), 0, EpochId(1));
        let entry =
            PathIndexEntry::new(b"toremove", ObjectId([2; 32]), [0u8; 16], ObjectKind::Blob)
                .test_unwrap();
        page.insert(entry, EpochId(1)).test_unwrap();
        page.remove(b"toremove", EpochId(2)).test_unwrap();
        assert!(page.lookup(b"toremove").is_none());
        assert_eq!(page.len(), 0);
    }
}
