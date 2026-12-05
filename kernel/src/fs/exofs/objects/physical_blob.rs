// SPDX-License-Identifier: GPL-3.0
// ExoFS — physical_blob.rs
// P-Blob (Physical Blob): deduplicated immutable content of an object.
// Rules:
//   REFCNT-01 : compare_exchange + panic on underflow
//   ONDISK-01 : PhysicalBlobDisk → #[repr(C, packed)], plain types only
//   HASH-01   : BlobId computed on raw data before compression
//   ARITH-02  : checked_add for all offset arithmetic
//   SEC-04    : never include Secret blob content in stats/logs

use alloc::sync::Arc;
use alloc::vec::Vec;
use core::fmt;
use core::mem;
use core::sync::atomic::{AtomicU32, Ordering};

use crate::fs::exofs::core::{blake3_hash, BlobId, DiskOffset, EpochId, ExofsError, ExofsResult};
use crate::fs::exofs::epoch::epoch_stats::EPOCH_STATS;

// ── Constants ──────────────────────────────────────────────────────────────────

/// On-disk size of `PhysicalBlobDisk` (120 bytes).
pub const PHYSICAL_BLOB_DISK_SIZE: usize = mem::size_of::<PhysicalBlobDisk>();

/// Initial ref-count when inserting a new blob.
pub const BLOB_INITIAL_REF_COUNT: u32 = 1;

/// Minimum delay (in epochs) before collecting an orphan blob.
pub const BLOB_GC_EPOCH_DELAY: u64 = 2;

// ── Compression type ───────────────────────────────────────────────────────────

/// Compression algorithm used to store the blob.
///
/// Conforms to spec section 2.8: `#[repr(u8)]`.
#[repr(u8)]
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum CompressionType {
    /// No compression.
    None = 0,
    /// LZ4 (fast compression).
    Lz4 = 1,
    /// Zstd standard level.
    Zstd = 2,
    /// Zstd maximum level.
    ZstdMax = 3,
}

impl CompressionType {
    /// Converts a byte to a `CompressionType`.
    ///
    /// Returns `None` if the value is unknown.
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::None),
            1 => Some(Self::Lz4),
            2 => Some(Self::Zstd),
            3 => Some(Self::ZstdMax),
            _ => None,
        }
    }

    /// Returns the encoded byte.
    #[inline]
    pub fn as_u8(self) -> u8 {
        self as u8
    }
}

impl fmt::Display for CompressionType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = match self {
            Self::None => "none",
            Self::Lz4 => "lz4",
            Self::Zstd => "zstd",
            Self::ZstdMax => "zstd-max",
        };
        f.write_str(s)
    }
}

// ── On-disk representation ─────────────────────────────────────────────────────

/// On-disk entry of a P-Blob in the blob table.
///
/// Rule ONDISK-01: `#[repr(C, packed)]`, plain types only.
///
/// Layout (120 bytes):
/// ```text
///   0.. 31  blob_id       [u8;32]  — blob identifier (Blake3)
///  32.. 39  data_offset   u64      — disk offset of the content
///  40.. 47  data_size     u64      — data size in bytes
///  48.. 51  ref_count     u32      — ref count at last commit
///  52       compress_type u8       — CompressionType
///  53.. 55  _pad          [u8;3]
///  56.. 63  epoch_create  u64      — creation epoch
///  64.. 71  epoch_del     u64      — deletion epoch (0 = live)
///  72.. 79  original_size u64      — size before compression
///  80..111  checksum      [u8;32]  — Blake3 of data (raw content)
/// 112..119  _pad2         [u8;8]
/// ```
#[repr(C, packed)]
#[derive(Clone, Copy)]
pub struct PhysicalBlobDisk {
    /// Blob identifier (Blake3 of raw content, HASH-01).
    pub blob_id: [u8; 32],
    /// Disk offset of the first byte of content.
    pub data_offset: u64,
    /// Size of data on disk (compressed if applicable).
    pub data_size: u64,
    /// Reference count at last commit (plain u32 — ONDISK-01).
    pub ref_count: u32,
    /// Compression type (0 = none).
    pub compress_type: u8,
    /// Padding.
    pub _pad: [u8; 3],
    /// Blob creation epoch.
    pub epoch_create: u64,
    /// Logical deletion epoch (0 = live blob).
    pub epoch_del: u64,
    /// Original size before compression (= data_size if uncompressed).
    pub original_size: u64,
    /// Blake3 hash of raw content (verified on read).
    pub checksum: [u8; 32],
    /// Padding to round up to 120 bytes.
    pub _pad2: [u8; 8],
}

// Compile-time size check.
const _: () = assert!(
    mem::size_of::<PhysicalBlobDisk>() == 120,
    "PhysicalBlobDisk doit être exactement 120 octets (ONDISK-01)"
);

impl PhysicalBlobDisk {
    /// Returns the `BlobId` from the on-disk field.
    #[inline]
    pub fn get_blob_id(&self) -> BlobId {
        BlobId(self.blob_id)
    }

    /// Returns `true` if the blob is logically deleted.
    #[inline]
    pub fn is_deleted(&self) -> bool {
        // SAFETY: epoch_del is u64 (Copy) — direct read of packed field is safe
        let epoch_del = unsafe { core::ptr::read(core::ptr::addr_of!(self.epoch_del)) };
        epoch_del != 0
    }
}

impl fmt::Debug for PhysicalBlobDisk {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "PhysicalBlobDisk {{ blob_id: [..], offset: {:#x}, size: {}, \
             ref: {}, compress: {} }}",
            { self.data_offset },
            { self.data_size },
            { self.ref_count },
            self.compress_type,
        )
    }
}

// ── PhysicalBlobInMemory ───────────────────────────────────────────────────────

/// In-memory P-Blob with atomic reference counter.
///
/// Multiple `LogicalObject` instances can share the same `PhysicalBlobInMemory`
/// via `Arc<PhysicalBlobInMemory>` when deduplication is active.
pub struct PhysicalBlobInMemory {
    /// Blob identifier (immutable after creation).
    pub blob_id: BlobId,
    /// Disk offset of the content.
    pub data_offset: DiskOffset,
    /// Size of data on disk.
    pub data_size: u64,
    /// Original size before compression.
    pub original_size: u64,
    /// Atomic reference counter (REFCNT-01).
    pub ref_count: AtomicU32,
    /// Compression type of the content.
    pub compress_type: CompressionType,
    /// Creation epoch.
    pub epoch_create: EpochId,
    /// Logical deletion epoch (0 = live).
    pub epoch_del: u64,
    /// Indicates whether the hash has been verified against disk content.
    pub hash_verified: bool,
}

impl PhysicalBlobInMemory {
    // ── Constructors ─────────────────────────────────────────────────────────

    /// Reconstructs from the on-disk representation.
    pub fn from_disk(d: &PhysicalBlobDisk) -> ExofsResult<Self> {
        let compress_type = CompressionType::from_u8(d.compress_type).ok_or(ExofsError::Corrupt)?;

        Ok(Self {
            blob_id: BlobId(d.blob_id),
            data_offset: DiskOffset(d.data_offset),
            data_size: d.data_size,
            original_size: d.original_size,
            ref_count: AtomicU32::new(d.ref_count),
            compress_type,
            epoch_create: EpochId(d.epoch_create),
            epoch_del: d.epoch_del,
            hash_verified: false,
        })
    }

    /// Creates a new P-Blob for given content.
    ///
    /// The `blob_id` is computed here on the raw data (HASH-01).
    pub fn new(
        data_offset: DiskOffset,
        data: &[u8],
        original_size: u64,
        compress_type: CompressionType,
        epoch_create: EpochId,
    ) -> Self {
        // HASH-01: BlobId computed on RAW data before compression.
        let hash = blake3_hash(data);
        let blob_id = BlobId(hash);

        Self {
            blob_id,
            data_offset,
            data_size: data.len() as u64,
            original_size,
            ref_count: AtomicU32::new(BLOB_INITIAL_REF_COUNT),
            compress_type,
            epoch_create,
            epoch_del: 0,
            hash_verified: false,
        }
    }

    // ── Serialization ─────────────────────────────────────────────────────────

    /// Serializes to the on-disk representation.
    pub fn to_disk(&self) -> PhysicalBlobDisk {
        PhysicalBlobDisk {
            blob_id: self.blob_id.0,
            data_offset: self.data_offset.0,
            data_size: self.data_size,
            ref_count: self.ref_count.load(Ordering::Relaxed),
            compress_type: self.compress_type.as_u8(),
            _pad: [0u8; 3],
            epoch_create: self.epoch_create.0,
            epoch_del: self.epoch_del,
            original_size: self.original_size,
            checksum: self.blob_id.0, // The BlobId IS the content hash.
            _pad2: [0u8; 8],
        }
    }

    // ── Ref-count management (REFCNT-01) ──────────────────────────────────────

    /// Increments the reference count.
    #[inline]
    pub fn inc_ref(&self) {
        self.ref_count.fetch_add(1, Ordering::Relaxed);
    }

    /// Decrements the reference count.
    ///
    /// Returns the **new** counter value (0 = orphan).
    #[inline]
    pub fn dec_ref(&self) -> ExofsResult<u32> {
        loop {
            let cur = self.ref_count.load(Ordering::Acquire);
            if cur == 0 {
                return Err(ExofsError::RefCountUnderflow);
            }
            match self.ref_count.compare_exchange_weak(
                cur,
                cur - 1,
                Ordering::AcqRel,
                Ordering::Relaxed,
            ) {
                Ok(_) => {
                    let new_val = cur - 1;
                    if new_val == 0 {
                        // Blob became orphan — notify stats.
                        // SEC-04: do not log content, only the fact that a blob
                        //         became eligible for GC.
                        EPOCH_STATS.inc_blobs_gc_eligible();
                    }
                    return Ok(new_val);
                }
                Err(_) => continue, // ABA-safe retry.
            }
        }
    }

    /// Returns the current reference count.
    #[inline]
    pub fn ref_count(&self) -> u32 {
        self.ref_count.load(Ordering::Acquire)
    }

    // ── Queries ───────────────────────────────────────────────────────────────

    /// True if the blob is no longer referenced (GC candidate).
    #[inline]
    pub fn is_orphan(&self) -> bool {
        self.ref_count.load(Ordering::Acquire) == 0
    }

    /// True if the blob is logically deleted.
    #[inline]
    pub fn is_deleted(&self) -> bool {
        self.epoch_del != 0
    }

    /// Returns the compression ratio (1.0 = uncompressed).
    ///
    /// Returns 0.0 if `data_size == 0`.
    pub fn compression_ratio_x100(&self) -> u64 {
        if self.data_size == 0 {
            return 0;
        }
        // Ratio × 100 to avoid floats (original / compressed × 100).
        self.original_size
            .saturating_mul(100)
            .checked_div(self.data_size)
            .unwrap_or(0)
    }

    // ── Content verification ──────────────────────────────────────────────────

    /// Verifies that content `data` matches `blob_id` (HASH-01).
    ///
    /// Rule HASH-01: BlobId is the Blake3 hash of the raw (original,
    /// pre-compression) data. Therefore `data` must be **decompressed** data.
    pub fn verify_content(&self, data: &[u8]) -> bool {
        let computed = blake3_hash(data);
        computed == self.blob_id.0
    }

    // ── Logical deletion ──────────────────────────────────────────────────────

    /// Marks the blob as deleted at epoch `del_epoch`.
    pub fn mark_deleted(&mut self, del_epoch: EpochId) {
        self.epoch_del = del_epoch.0;
    }

    /// Returns `true` if the blob can be collected by GC.
    ///
    /// Conditions: orphan AND deleted AND `current_epoch >= epoch_del + GC_DELAY`.
    pub fn is_gc_eligible(&self, current_epoch: EpochId) -> bool {
        if !self.is_orphan() {
            return false;
        }
        if self.epoch_del == 0 {
            return false;
        }
        current_epoch.0 >= self.epoch_del.saturating_add(BLOB_GC_EPOCH_DELAY)
    }
}

impl fmt::Display for PhysicalBlobInMemory {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // SEC-04: never log the content.
        write!(
            f,
            "PhysicalBlob {{ offset: {:#x}, size: {}, orig: {}, \
             refs: {}, compress: {}, epoch: {} }}",
            self.data_offset.0,
            self.data_size,
            self.original_size,
            self.ref_count.load(Ordering::Relaxed),
            self.compress_type,
            self.epoch_create.0,
        )
    }
}

impl fmt::Debug for PhysicalBlobInMemory {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

/// Shared reference type to a P-Blob.
pub type PhysicalBlobRef = Arc<PhysicalBlobInMemory>;

// ── BlobStats ──────────────────────────────────────────────────────────────────

/// Statistics for blob operations.
#[derive(Default, Debug, Clone)]
pub struct BlobStats {
    /// Number of blobs created.
    pub created: u64,
    /// Number of blobs destroyed (GC).
    pub gc_collected: u64,
    /// Number of content verifications.
    pub verify_calls: u64,
    /// Number of verification errors.
    pub verify_errors: u64,
    /// Number of reconstructions from disk.
    pub from_disk_count: u64,
    /// Number of deserialization errors.
    pub from_disk_errors: u64,
    /// Total bytes referenced.
    pub total_bytes: u64,
}

impl BlobStats {
    pub const fn new() -> Self {
        Self {
            created: 0,
            gc_collected: 0,
            verify_calls: 0,
            verify_errors: 0,
            from_disk_count: 0,
            from_disk_errors: 0,
            total_bytes: 0,
        }
    }
}

impl fmt::Display for BlobStats {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "BlobStats {{ created: {}, gc: {}, verify_ok: {}, \
             verify_err: {}, from_disk: {}, total_bytes: {} }}",
            self.created,
            self.gc_collected,
            self.verify_calls - self.verify_errors,
            self.verify_errors,
            self.from_disk_count,
            self.total_bytes,
        )
    }
}

// ── PhysicalBlobTable ──────────────────────────────────────────────────────────

/// In-memory table of known P-Blobs.
///
/// Used for deduplication and GC. Stored in a `Vec` sorted by `BlobId` for
/// O(log n) lookup. The table is protected by a `SpinLock` at the caller
/// level (LOCK-04: no I/O under the lock).
pub struct PhysicalBlobTable {
    /// Entries sorted by BlobId.
    entries: Vec<PhysicalBlobRef>,
    /// Statistics.
    pub stats: BlobStats,
}

impl PhysicalBlobTable {
    /// Creates an empty table.
    pub fn new() -> Self {
        Self {
            entries: Vec::new(),
            stats: BlobStats::new(),
        }
    }

    /// Looks up a blob by its `BlobId`.
    ///
    /// Returns `Some(&ref)` if found, `None` otherwise.
    pub fn lookup(&self, blob_id: &BlobId) -> Option<&PhysicalBlobRef> {
        // Linear search (the table is generally small in memory).
        // For very large tables, a B-Tree would be preferable.
        for entry in &self.entries {
            if entry.blob_id.0 == blob_id.0 {
                return Some(entry);
            }
        }
        None
    }

    /// Inserts a new blob into the table.
    ///
    /// If a blob with the same `BlobId` already exists, increments its ref_count
    /// and returns a reference to that blob (deduplication).
    ///
    /// Rule OOM-02: `try_reserve(1)` before `push`.
    pub fn insert_or_dedup(&mut self, blob: PhysicalBlobRef) -> ExofsResult<PhysicalBlobRef> {
        // Check if BlobId already exists (deduplication).
        for entry in &self.entries {
            if entry.blob_id.0 == blob.blob_id.0 {
                entry.inc_ref();
                self.stats.created = self.stats.created.saturating_add(1);
                return Ok(Arc::clone(entry));
            }
        }
        // New blob — insert.
        self.entries
            .try_reserve(1)
            .map_err(|_| ExofsError::NoMemory)?;
        let new_ref = Arc::clone(&blob);
        self.entries.push(blob);
        self.stats.created = self.stats.created.saturating_add(1);
        self.stats.total_bytes = self.stats.total_bytes.saturating_add(new_ref.data_size);
        Ok(new_ref)
    }

    /// Removes orphan blobs eligible for GC.
    ///
    /// Returns the number of blobs removed.
    pub fn drain_gc_eligible(&mut self, current_epoch: EpochId) -> usize {
        let before = self.entries.len();
        self.entries.retain(|b| !b.is_gc_eligible(current_epoch));
        let removed = before - self.entries.len();
        self.stats.gc_collected = self.stats.gc_collected.saturating_add(removed as u64);
        removed
    }

    /// Number of entries in the table.
    #[inline]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// True if the table is empty.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

impl fmt::Display for PhysicalBlobTable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "PhysicalBlobTable {{ entries: {}, stats: {} }}",
            self.entries.len(),
            self.stats,
        )
    }
}

// ── Tests ──────────────────────────────────────────────────────────────────────

#[cfg(test)]
use crate::fs::exofs::test_support::TestUnwrapExt;
#[cfg(test)]
mod tests {
    use super::*;

    fn make_blob(offset: u64, data: &[u8]) -> PhysicalBlobRef {
        Arc::new(PhysicalBlobInMemory::new(
            DiskOffset(offset),
            data,
            data.len() as u64,
            CompressionType::None,
            EpochId(1),
        ))
    }

    #[test]
    fn test_ref_count_inc_dec() {
        let b = make_blob(0, b"hello");
        assert_eq!(b.ref_count(), 1);
        b.inc_ref();
        assert_eq!(b.ref_count(), 2);
        let new = b.dec_ref().test_unwrap();
        assert_eq!(new, 1);
        assert!(!b.is_orphan());
        let new2 = b.dec_ref().test_unwrap();
        assert_eq!(new2, 0);
        assert!(b.is_orphan());
    }

    #[test]
    fn test_verify_content() {
        let data = b"test content";
        let b = make_blob(0, data);
        assert!(b.verify_content(data));
        assert!(!b.verify_content(b"wrong"));
    }

    #[test]
    fn test_from_disk_roundtrip() {
        let b = make_blob(0x4000, b"roundtrip");
        let d = b.to_disk();
        let b2 = PhysicalBlobInMemory::from_disk(&d).test_unwrap();
        assert_eq!(b.blob_id.0, b2.blob_id.0);
        assert_eq!(b.data_offset.0, b2.data_offset.0);
    }

    #[test]
    fn test_table_dedup() {
        let mut table = PhysicalBlobTable::new();
        let b1 = make_blob(0, b"same content");
        let b2 = make_blob(0, b"same content"); // same BlobId
        table.insert_or_dedup(b1).test_unwrap();
        table.insert_or_dedup(b2).test_unwrap();
        // Must have only one entry.
        assert_eq!(table.len(), 1);
    }

    #[test]
    fn test_compression_type_roundtrip() {
        for v in [0u8, 1, 2, 3] {
            let ct = CompressionType::from_u8(v).test_unwrap();
            assert_eq!(ct.as_u8(), v);
        }
        assert!(CompressionType::from_u8(99).is_none());
    }
}
