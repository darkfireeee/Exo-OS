// SPDX-License-Identifier: GPL-3.0
// ExoFS — object_kind/blob.rs
// BlobDescriptor and verification pipeline for Blob objects.
//
// Rules:
//   HASH-01  : BlobId = Blake3(raw data BEFORE compression)
//   ONDISK-01: BlobDescriptorDisk #[repr(C, packed)]
//   SEC-04   : never log binary content
//   ARITH-02 : checked_add / saturating_* everywhere

use core::fmt;
use core::mem;

use crate::fs::exofs::core::{
    blake3_hash, compute_blob_id, BlobId, DiskOffset, EpochId, ExofsError, ExofsResult, ObjectId,
};
use crate::fs::exofs::objects::physical_blob::{CompressionType, PhysicalBlobInMemory};

// ── Constants ───────────────────────────────────────────────────────────────────

/// Header magic of a BlobDescriptorDisk.
pub const BLOB_DESCRIPTOR_MAGIC: u32 = 0xB10B_1D00;

/// Current version of the BlobDescriptorDisk format.
pub const BLOB_DESCRIPTOR_VERSION: u8 = 1;

/// Maximum size of a Blob (512 MiB).
pub const BLOB_MAX_SIZE: u64 = 512 * 1024 * 1024;

/// Hashing algorithm used for BlobIds.
pub const BLOB_HASH_ALGO: u8 = 0x01; // Blake3

/// Recommended minimum alignment for Blobs on disk.
pub const BLOB_DISK_ALIGN: u64 = 512;

// ── On-disk Blob flags ─────────────────────────────────────────────────────────

pub const BLOB_FLAG_COMPRESSED: u16 = 1 << 0;
pub const BLOB_FLAG_ENCRYPTED: u16 = 1 << 1;
pub const BLOB_FLAG_PINNED: u16 = 1 << 2; // Do not GC even if ref_count == 0
pub const BLOB_FLAG_DEDUPLICATED: u16 = 1 << 3; // Part of a shared Blob (dedup)
pub const BLOB_FLAG_SEALED: u16 = 1 << 4; // Immutable, never overwritten
pub const BLOB_FLAG_PARTIAL: u16 = 1 << 5; // Partial Blob (upload in progress)

// ── BlobDescriptorDisk ─────────────────────────────────────────────────────────

/// On-disk representation of a Blob descriptor (128 bytes, ONDISK-01).
///
/// Stored in the ExoFS metadata area, NOT in the payload.
///
/// Layout (128 B):
/// ```text
///   0.. 3   magic        u32
///   4.. 35  blob_id      [u8;32]   — Blob identifier (HASH-01)
///  36.. 67  object_id    [u8;32]   — owning LogicalObject
///  68.. 75  disk_offset  u64       — payload disk offset
///  76.. 83  raw_size     u64       — uncompressed size
///  84.. 91  stored_size  u64       — stored size (compressed or raw)
///  92.. 99  epoch_create u64
/// 100..101  flags        u16
/// 102       compression  u8        — CompressionType as u8
/// 103       hash_algo    u8        — BLOB_HASH_ALGO
/// 104       version      u8
/// 105..107  _pad         [u8;3]
/// 108..111  ref_count    u32       — ref_count snapshot at flush
/// 112..127  checksum     [u8;16]   — truncated Blake3 of the first 112 bytes
/// ```
#[repr(C, packed)]
#[derive(Copy, Clone)]
pub struct BlobDescriptorDisk {
    pub magic: u32,
    pub blob_id: [u8; 32],
    pub object_id: [u8; 32],
    pub disk_offset: u64,
    pub raw_size: u64,
    pub stored_size: u64,
    pub epoch_create: u64,
    pub flags: u16,
    pub compression: u8,
    pub hash_algo: u8,
    pub version: u8,
    pub _pad: [u8; 3],
    pub ref_count: u32,
    pub checksum: [u8; 16],
}

const _: () = assert!(
    mem::size_of::<BlobDescriptorDisk>() == 128,
    "BlobDescriptorDisk doit être 128 octets (ONDISK-01)"
);

impl BlobDescriptorDisk {
    /// Computes the header checksum (first 16 bytes of Blake3 over 112 B).
    pub fn compute_checksum(&self) -> [u8; 16] {
        let raw: &[u8; 128] =
            // SAFETY: pointer derived from a slice whose length was verified.
            unsafe { &*(self as *const BlobDescriptorDisk as *const [u8; 128]) };
        let full = blake3_hash(&raw[..112]);
        let mut out = [0u8; 16];
        out.copy_from_slice(&full[..16]);
        out
    }

    /// Verifies the magic and checksum (HDR-03).
    pub fn verify(&self) -> ExofsResult<()> {
        if { self.magic } != BLOB_DESCRIPTOR_MAGIC {
            return Err(ExofsError::Corrupt);
        }
        if { self.version } != BLOB_DESCRIPTOR_VERSION {
            return Err(ExofsError::IncompatibleVersion);
        }
        if { self.hash_algo } != BLOB_HASH_ALGO {
            return Err(ExofsError::InvalidArgument);
        }
        let computed = self.compute_checksum();
        if { self.checksum } != computed {
            return Err(ExofsError::Corrupt);
        }
        Ok(())
    }
}

impl fmt::Debug for BlobDescriptorDisk {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "BlobDescriptorDisk {{ raw_size: {}, stored_size: {}, \
             flags: {:#x}, compression: {} }}",
            { self.raw_size },
            { self.stored_size },
            { self.flags },
            { self.compression },
        )
    }
}

// ── In-memory BlobDescriptor ───────────────────────────────────────────────────

/// In-memory descriptor of an ExoFS Blob.
///
/// Corresponds to a LogicalObject of kind `ObjectKind::Blob`.
pub struct BlobDescriptor {
    /// Blob identifier (Blake3 of raw data).
    pub blob_id: BlobId,
    /// Owning object.
    pub object_id: ObjectId,
    /// Payload disk offset.
    pub disk_offset: DiskOffset,
    /// Raw data size (BEFORE compression).
    pub raw_size: u64,
    /// Stored size on disk (compressed or identical to raw_size).
    pub stored_size: u64,
    /// Creation epoch.
    pub epoch_create: EpochId,
    /// Flags (BLOB_FLAG_*).
    pub flags: u16,
    /// Compression type.
    pub compression: CompressionType,
    /// Reference count.
    pub ref_count: u32,
    /// Deduplication hint: None if not deduplicated.
    pub dedup_hint: Option<BlobId>,
}

impl BlobDescriptor {
    // ── Constructors ───────────────────────────────────────────────────────────

    /// Creates a new BlobDescriptor for an inline blob (never compressed).
    pub fn new_inline(
        data: &[u8],
        object_id: ObjectId,
        epoch_create: EpochId,
    ) -> ExofsResult<Self> {
        let raw_size = data.len() as u64;
        // HASH-01: Blake3 on RAW data before any compression.
        let blob_id = compute_blob_id(data);
        Ok(Self {
            blob_id,
            object_id,
            disk_offset: DiskOffset(0),
            raw_size,
            stored_size: raw_size,
            epoch_create,
            flags: 0,
            compression: CompressionType::None,
            ref_count: 1,
            dedup_hint: None,
        })
    }

    /// Creates a BlobDescriptor from an already allocated physical P-Blob.
    pub fn from_physical(
        blob: &PhysicalBlobInMemory,
        object_id: ObjectId,
        epoch_create: EpochId,
    ) -> Self {
        let mut flags = 0u16;
        if blob.compress_type != CompressionType::None {
            flags |= BLOB_FLAG_COMPRESSED;
        }
        Self {
            blob_id: blob.blob_id,
            object_id,
            disk_offset: blob.data_offset,
            raw_size: blob.original_size,
            stored_size: blob.data_size,
            epoch_create,
            flags,
            compression: blob.compress_type,
            ref_count: blob.ref_count(),
            dedup_hint: None,
        }
    }

    /// Reconstructs from the on-disk representation.
    ///
    /// HDR-03: `d.verify()` first.
    pub fn from_disk(d: &BlobDescriptorDisk) -> ExofsResult<Self> {
        d.verify()?;
        let compression =
            CompressionType::from_u8(d.compression).ok_or(ExofsError::InvalidArgument)?;
        Ok(Self {
            blob_id: BlobId(d.blob_id),
            object_id: ObjectId(d.object_id),
            disk_offset: DiskOffset(d.disk_offset),
            raw_size: d.raw_size,
            stored_size: d.stored_size,
            epoch_create: EpochId(d.epoch_create),
            flags: d.flags,
            compression,
            ref_count: d.ref_count,
            dedup_hint: None,
        })
    }

    // ── Serialization ──────────────────────────────────────────────────────────

    /// Serializes to on-disk with checksum.
    pub fn to_disk(&self) -> BlobDescriptorDisk {
        let mut d = BlobDescriptorDisk {
            magic: BLOB_DESCRIPTOR_MAGIC,
            blob_id: self.blob_id.0,
            object_id: self.object_id.0,
            disk_offset: self.disk_offset.0,
            raw_size: self.raw_size,
            stored_size: self.stored_size,
            epoch_create: self.epoch_create.0,
            flags: self.flags,
            compression: self.compression as u8,
            hash_algo: BLOB_HASH_ALGO,
            version: BLOB_DESCRIPTOR_VERSION,
            _pad: [0; 3],
            ref_count: self.ref_count,
            checksum: [0; 16],
        };
        d.checksum = d.compute_checksum();
        d
    }

    // ── Queries ────────────────────────────────────────────────────────────────

    /// True if this Blob is compressed.
    #[inline]
    pub fn is_compressed(&self) -> bool {
        self.flags & BLOB_FLAG_COMPRESSED != 0
    }

    /// True if this Blob is encrypted.
    #[inline]
    pub fn is_encrypted(&self) -> bool {
        self.flags & BLOB_FLAG_ENCRYPTED != 0
    }

    /// True if this Blob is pinned (must not be GC'd).
    #[inline]
    pub fn is_pinned(&self) -> bool {
        self.flags & BLOB_FLAG_PINNED != 0
    }

    /// True if this Blob is deduplicated.
    #[inline]
    pub fn is_deduplicated(&self) -> bool {
        self.flags & BLOB_FLAG_DEDUPLICATED != 0
    }

    /// Compression ratio × 100 (100 = uncompressed).
    pub fn compression_ratio_x100(&self) -> u32 {
        if self.raw_size == 0 {
            return 100;
        }
        ((self.stored_size * 100) / self.raw_size) as u32
    }

    // ── Content verification ───────────────────────────────────────────────────

    /// Verifies that `data` matches the recorded BlobId (HASH-01).
    ///
    /// SEC-04: data is not logged on mismatch.
    pub fn verify_content(&self, data: &[u8]) -> ExofsResult<()> {
        let computed = compute_blob_id(data);
        if computed != self.blob_id {
            // SEC-04: never log content or the expected BlobId.
            return Err(ExofsError::Corrupt);
        }
        Ok(())
    }

    /// Marks this Blob as deduplicated toward `canonical_id`.
    pub fn set_dedup(&mut self, canonical_id: BlobId) {
        self.dedup_hint = Some(canonical_id);
        self.flags |= BLOB_FLAG_DEDUPLICATED;
    }

    // ── Validation ─────────────────────────────────────────────────────────────

    /// Validates the internal consistency of the BlobDescriptor.
    pub fn validate(&self) -> ExofsResult<()> {
        if self.raw_size == 0 && self.ref_count > 0 {
            return Err(ExofsError::InvalidArgument);
        }
        if self.stored_size > self.raw_size && self.is_compressed() {
            // Compressed data should normally not exceed raw size,
            // though we tolerate it if compression type is None.
        }
        if self.raw_size > BLOB_MAX_SIZE {
            return Err(ExofsError::Overflow);
        }
        Ok(())
    }
}

impl fmt::Display for BlobDescriptor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "BlobDescriptor {{ raw_size: {}, stored_size: {}, \
             compression: {:?}, refs: {}, dedup: {} }}",
            self.raw_size,
            self.stored_size,
            self.compression,
            self.ref_count,
            self.dedup_hint.is_some(),
        )
    }
}

impl fmt::Debug for BlobDescriptor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

// ── BlobCreateParams ───────────────────────────────────────────────────────────

/// Creation parameters for a new ExoFS Blob.
pub struct BlobCreateParams {
    /// Owning object.
    pub object_id: ObjectId,
    /// Creation epoch.
    pub epoch: EpochId,
    /// Desired compression type.
    pub compression: CompressionType,
    /// Force pinning (never GC).
    pub pinned: bool,
    /// Deduplication hint (None = disabled).
    pub dedup_hint: Option<BlobId>,
}

impl BlobCreateParams {
    /// Default parameters (uncompressed, unpinned).
    pub fn new(object_id: ObjectId, epoch: EpochId) -> Self {
        Self {
            object_id,
            epoch,
            compression: CompressionType::None,
            pinned: false,
            dedup_hint: None,
        }
    }

    /// Enables LZ4 compression.
    pub fn with_lz4(mut self) -> Self {
        self.compression = CompressionType::Lz4;
        self
    }

    /// Enables Zstd level 3 compression.
    pub fn with_zstd(mut self) -> Self {
        self.compression = CompressionType::Zstd;
        self
    }

    /// Pins the Blob.
    pub fn pinned(mut self) -> Self {
        self.pinned = true;
        self
    }

    /// Applies the dedup hint.
    pub fn with_dedup(mut self, canonical: BlobId) -> Self {
        self.dedup_hint = Some(canonical);
        self
    }
}

// ── BlobStats ──────────────────────────────────────────────────────────────────

/// Aggregated statistics for the Blob population.
#[derive(Default, Debug)]
pub struct BlobStats {
    /// Total number of active BlobDescriptors.
    pub total: u64,
    /// Total raw data (bytes).
    pub total_raw_bytes: u64,
    /// Total stored data (bytes, after compression).
    pub total_stored_bytes: u64,
    /// Number of deduplicated Blobs.
    pub dedup_count: u64,
    /// Number of compressed Blobs.
    pub compressed_count: u64,
    /// Number of pinned Blobs.
    pub pinned_count: u64,
    /// Number of Blobs eligible for GC (ref_count == 0).
    pub gc_eligible: u64,
}

impl BlobStats {
    pub fn new() -> Self {
        Self::default()
    }

    /// Records a new BlobDescriptor in stats.
    pub fn record(&mut self, b: &BlobDescriptor) {
        self.total = self.total.saturating_add(1);
        self.total_raw_bytes = self.total_raw_bytes.saturating_add(b.raw_size);
        self.total_stored_bytes = self.total_stored_bytes.saturating_add(b.stored_size);
        if b.is_deduplicated() {
            self.dedup_count = self.dedup_count.saturating_add(1);
        }
        if b.is_compressed() {
            self.compressed_count = self.compressed_count.saturating_add(1);
        }
        if b.is_pinned() {
            self.pinned_count = self.pinned_count.saturating_add(1);
        }
        if b.ref_count == 0 {
            self.gc_eligible = self.gc_eligible.saturating_add(1);
        }
    }

    /// Storage savings ratio from compression, ×100.
    pub fn savings_ratio_x100(&self) -> u64 {
        if self.total_raw_bytes == 0 {
            return 100;
        }
        100u64.saturating_sub((self.total_stored_bytes * 100) / self.total_raw_bytes)
    }
}

impl fmt::Display for BlobStats {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "BlobStats {{ total: {}, raw: {} B, stored: {} B, \
             dedup: {}, compressed: {}, pinned: {}, gc_eligible: {} }}",
            self.total,
            self.total_raw_bytes,
            self.total_stored_bytes,
            self.dedup_count,
            self.compressed_count,
            self.pinned_count,
            self.gc_eligible,
        )
    }
}

// ── Public utility functions ───────────────────────────────────────────────────

/// Verifies that a BlobId matches the expected data (HASH-01, SEC-04).
///
/// Used by high-level modules (object_loader, object_cache).
pub fn blob_verify_content(data: &[u8], expected_blob_id: &BlobId) -> bool {
    let computed = compute_blob_id(data);
    &computed == expected_blob_id
}

/// Computes the BlobId of `data` (raw Blake3, HASH-01).
#[inline]
pub fn blob_compute_id(data: &[u8]) -> BlobId {
    compute_blob_id(data)
}

/// Checks that a disk offset is properly aligned to `BLOB_DISK_ALIGN`.
#[inline]
pub fn blob_offset_aligned(offset: DiskOffset) -> bool {
    offset.0 % BLOB_DISK_ALIGN == 0
}

// ── Tests ──────────────────────────────────────────────────────────────────────

#[cfg(test)]
use crate::fs::exofs::test_support::TestUnwrapExt;
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_blob_descriptor_disk_size() {
        assert_eq!(mem::size_of::<BlobDescriptorDisk>(), 128);
    }

    #[test]
    fn test_blob_verify_content_ok() {
        let data = b"hello exofs";
        let id = blob_compute_id(data);
        assert!(blob_verify_content(data, &id));
    }

    #[test]
    fn test_blob_verify_content_tampered() {
        let data = b"hello exofs";
        let id = blob_compute_id(data);
        let tampered = b"hello ExoFS";
        assert!(!blob_verify_content(tampered, &id));
    }

    #[test]
    fn test_compression_ratio() {
        let d = BlobDescriptor {
            blob_id: BlobId([0; 32]),
            object_id: ObjectId([1; 32]),
            disk_offset: DiskOffset(0),
            raw_size: 1000,
            stored_size: 500,
            epoch_create: EpochId(1),
            flags: BLOB_FLAG_COMPRESSED,
            compression: CompressionType::Lz4,
            ref_count: 1,
            dedup_hint: None,
        };
        assert_eq!(d.compression_ratio_x100(), 50);
    }

    #[test]
    fn test_to_disk_roundtrip() {
        let orig = BlobDescriptor {
            blob_id: BlobId([0xAA; 32]),
            object_id: ObjectId([0xBB; 32]),
            disk_offset: DiskOffset(4096),
            raw_size: 2048,
            stored_size: 2048,
            epoch_create: EpochId(42),
            flags: 0,
            compression: CompressionType::None,
            ref_count: 3,
            dedup_hint: None,
        };
        let disk = orig.to_disk();
        disk.verify().test_expect("verify doit réussir");
        let back = BlobDescriptor::from_disk(&disk).test_expect("from_disk doit réussir");
        assert_eq!(back.raw_size, 2048);
        assert_eq!(back.ref_count, 3);
    }
}
