//! object_writer.rs — ExoFS object writing
//!
//! An ExoFS object is a named entity (ObjectId) composed of one or more blobs.
//! The ObjectHeader (128 bytes) precedes the content on disk.
//!
//! Write pipeline:
//!   data -> split into blobs -> write blobs -> write ObjectHeader -> write ExtentMap
//!
//! Spec rules:
//!   WRITE-02 : verify bytes_written == expected after each write
//!   HDR-03   : ObjectHeader with magic + checksum BEFORE payload
//!   ONDISK-03: no AtomicXxx in #[repr(C)] structs
//!   ARITH-02 : systematic checked_add / checked_mul
//!   OOM-02   : try_reserve before every Vec::push

extern crate alloc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};

use crate::fs::exofs::core::blob_id::{blake3_hash, compute_blob_id};
use crate::fs::exofs::core::{BlobId, DiskOffset, EpochId, ExofsError, ExofsResult, ObjectId};
use crate::fs::exofs::storage::blob_writer::{BlobWriteResult, BlobWriter, BlobWriterConfig};
use crate::fs::exofs::storage::compression_choice::{CompressionType, ContentHint};
use crate::fs::exofs::storage::layout::{align_up, BLOCK_SIZE};
use crate::fs::exofs::storage::storage_stats::STORAGE_STATS;

// ─────────────────────────────────────────────────────────────
// Constants
// ─────────────────────────────────────────────────────────────

/// Object header magic: "EXOB"
pub const OBJECT_HEADER_MAGIC: u32 = 0x4558_4F42;

/// Fixed object header size (128 bytes — ONDISK-03)
pub const OBJECT_HEADER_SIZE: usize = 128;

/// Object format version
pub const OBJECT_FORMAT_VERSION: u8 = 1;

/// Maximum size of an inline object (data stored directly inside the object)
pub const OBJECT_INLINE_MAX: usize = 4096 - OBJECT_HEADER_SIZE;

/// Blob chunking size (512 KiB)
pub const OBJECT_BLOB_CHUNK: usize = 512 * 1024;

/// Maximum object size (4 GiB)
pub const OBJECT_MAX_SIZE: usize = 4 * 1024 * 1024 * 1024;

/// Maximum number of blobs per object
pub const OBJECT_MAX_BLOBS: usize = 65536;
/// On-disk size of a blob reference in the ExtentMap.
const OBJECT_BLOB_REF_DISK_SIZE: usize = 44;

// ─────────────────────────────────────────────────────────────
// On-disk structures (repr C — ONDISK-03)
// ─────────────────────────────────────────────────────────────

/// Object type
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ObjectType {
    Regular = 0,
    Directory = 1,
    Symlink = 2,
    Device = 3,
    Metadata = 4,
}

/// On-disk object header (OBJECT_HEADER_SIZE = 128 bytes)
#[repr(C)]
#[derive(Clone, Copy)]
pub struct ObjectHeaderDisk {
    /// Magic "EXOB"
    pub magic: u32,
    /// Format version
    pub version: u8,
    /// Object type (ObjectType)
    pub object_type: u8,
    /// Flags (bit0=single-blob direct, bit1=multi-blob, bit2=encrypted)
    pub flags: u8,
    /// Reserved
    pub _reserved0: u8,
    /// Blob count
    pub blob_count: u32,
    /// Total content size (logical, before chunking)
    pub content_size: u64,
    /// ObjectId
    pub object_id: [u8; 32],
    /// Creation epoch
    pub epoch: u64,
    /// Data location offset:
    /// - first blob for single-blob objects
    /// - ExtentMap for multi-blob objects
    /// - 0 if empty object
    pub extent_map_offset: u64,
    /// Blake3 checksum of full content (blake3 over raw data)
    pub content_hash: [u8; 32],
    /// Checksum of this header (first 4 bytes of blake3 over the first 124 bytes)
    pub header_checksum: [u8; 4],
    /// Explicit padding to maintain a stable 128-byte on-disk format.
    pub _pad1: [u8; 20],
}

const _: () = assert!(
    core::mem::size_of::<ObjectHeaderDisk>() == OBJECT_HEADER_SIZE,
    "ObjectHeaderDisk doit faire exactement 128 octets"
);

impl ObjectHeaderDisk {
    /// Computes the header checksum (over the first 124 bytes)
    pub fn compute_checksum(raw124: &[u8; 124]) -> [u8; 4] {
        let h = blake3_hash(raw124);
        [h[0], h[1], h[2], h[3]]
    }

    /// Verifies the checksum of this header (HDR-03)
    pub fn verify_checksum(&self) -> bool {
        let mut raw = self.as_bytes();
        raw[104..108].fill(0);
        let mut raw124 = [0u8; 124];
        raw124.copy_from_slice(&raw[..124]);
        let expected = Self::compute_checksum(&raw124);
        self.header_checksum == expected
    }

    /// Returns the raw bytes
    pub fn as_bytes(&self) -> [u8; OBJECT_HEADER_SIZE] {
        let mut raw = [0u8; OBJECT_HEADER_SIZE];
        raw[0..4].copy_from_slice(&self.magic.to_le_bytes());
        raw[4] = self.version;
        raw[5] = self.object_type;
        raw[6] = self.flags;
        raw[7] = self._reserved0;
        raw[8..12].copy_from_slice(&self.blob_count.to_le_bytes());
        raw[16..24].copy_from_slice(&self.content_size.to_le_bytes());
        raw[24..56].copy_from_slice(&self.object_id);
        raw[56..64].copy_from_slice(&self.epoch.to_le_bytes());
        raw[64..72].copy_from_slice(&self.extent_map_offset.to_le_bytes());
        raw[72..104].copy_from_slice(&self.content_hash);
        raw[104..108].copy_from_slice(&self.header_checksum);
        raw[108..128].copy_from_slice(&self._pad1);
        raw
    }

    pub fn from_bytes(raw: &[u8]) -> ExofsResult<Self> {
        if raw.len() < OBJECT_HEADER_SIZE {
            return Err(ExofsError::InvalidSize);
        }

        let mut object_id = [0u8; 32];
        object_id.copy_from_slice(&raw[24..56]);
        let mut content_hash = [0u8; 32];
        content_hash.copy_from_slice(&raw[72..104]);
        let mut header_checksum = [0u8; 4];
        header_checksum.copy_from_slice(&raw[104..108]);
        let mut pad1 = [0u8; 20];
        pad1.copy_from_slice(&raw[108..128]);

        Ok(Self {
            magic: u32::from_le_bytes(
                raw[0..4]
                    .try_into()
                    .map_err(|_| ExofsError::CorruptedStructure)?,
            ),
            version: raw[4],
            object_type: raw[5],
            flags: raw[6],
            _reserved0: raw[7],
            blob_count: u32::from_le_bytes(
                raw[8..12]
                    .try_into()
                    .map_err(|_| ExofsError::CorruptedStructure)?,
            ),
            content_size: u64::from_le_bytes(
                raw[16..24]
                    .try_into()
                    .map_err(|_| ExofsError::CorruptedStructure)?,
            ),
            object_id,
            epoch: u64::from_le_bytes(
                raw[56..64]
                    .try_into()
                    .map_err(|_| ExofsError::CorruptedStructure)?,
            ),
            extent_map_offset: u64::from_le_bytes(
                raw[64..72]
                    .try_into()
                    .map_err(|_| ExofsError::CorruptedStructure)?,
            ),
            content_hash,
            header_checksum,
            _pad1: pad1,
        })
    }
}

// ─────────────────────────────────────────────────────────────
// Reference to a blob in an object
// ─────────────────────────────────────────────────────────────

/// Reference to a blob (stored in the ExtentMap or inline)
#[derive(Debug, Clone)]
pub struct BlobRef {
    /// Blob identifier
    pub blob_id: BlobId,
    /// Disk offset of the blob
    pub offset: DiskOffset,
    /// Original size of the blob
    pub size: u32,
    /// Chunk index in the object
    pub chunk_index: u32,
}

// ─────────────────────────────────────────────────────────────
// Configuration
// ─────────────────────────────────────────────────────────────

/// Configuration for writing an object
#[derive(Clone)]
pub struct ObjectWriterConfig {
    pub object_type: ObjectType,
    pub epoch: EpochId,
    pub compression_hint: ContentHint,
    pub forced_algo: Option<CompressionType>,
    pub dedup_enabled: bool,
    pub blob_chunk_size: usize,
}

impl Default for ObjectWriterConfig {
    fn default() -> Self {
        Self {
            object_type: ObjectType::Regular,
            epoch: EpochId(0),
            compression_hint: ContentHint::Unknown,
            forced_algo: None,
            dedup_enabled: true,
            blob_chunk_size: OBJECT_BLOB_CHUNK,
        }
    }
}

impl ObjectWriterConfig {
    pub fn new(epoch: EpochId) -> Self {
        Self {
            epoch,
            ..Default::default()
        }
    }

    pub fn with_type(mut self, t: ObjectType) -> Self {
        self.object_type = t;
        self
    }

    pub fn with_hint(mut self, h: ContentHint) -> Self {
        self.compression_hint = h;
        self
    }

    pub fn no_dedup(mut self) -> Self {
        self.dedup_enabled = false;
        self
    }

    pub fn with_chunk_size(mut self, sz: usize) -> Self {
        self.blob_chunk_size = sz.max(BLOCK_SIZE as usize).min(OBJECT_MAX_SIZE);
        self
    }
}

// ─────────────────────────────────────────────────────────────
// Write result
// ─────────────────────────────────────────────────────────────

/// Result of writing an object
#[derive(Debug, Clone)]
pub struct ObjectWriteResult {
    pub object_id: ObjectId,
    pub header_offset: DiskOffset,
    pub extent_map_offset: DiskOffset,
    pub content_size: u64,
    pub disk_size: u64,
    pub blob_count: u32,
    pub epoch: EpochId,
    pub blobs: Vec<BlobRef>,
    pub content_hash: [u8; 32],
}

impl ObjectWriteResult {
    /// Bytes saved by compression/dedup
    pub fn savings_bytes(&self, original_stored: u64) -> u64 {
        self.content_size.saturating_sub(original_stored)
    }
}

// ─────────────────────────────────────────────────────────────
// Global statistics
// ─────────────────────────────────────────────────────────────

pub struct ObjectWriterStats {
    pub total_objects: AtomicU64,
    pub total_bytes_written: AtomicU64,
    pub total_blobs_created: AtomicU64,
    pub multi_blob_objects: AtomicU64,
    pub write_errors: AtomicU64,
    pub header_writes: AtomicU64,
}

pub static OBJECT_WRITER_STATS: ObjectWriterStats = ObjectWriterStats {
    total_objects: AtomicU64::new(0),
    total_bytes_written: AtomicU64::new(0),
    total_blobs_created: AtomicU64::new(0),
    multi_blob_objects: AtomicU64::new(0),
    write_errors: AtomicU64::new(0),
    header_writes: AtomicU64::new(0),
};

impl ObjectWriterStats {
    pub fn snapshot(&self) -> ObjectWriterStatsSnapshot {
        ObjectWriterStatsSnapshot {
            total_objects: self.total_objects.load(Ordering::Relaxed),
            total_bytes_written: self.total_bytes_written.load(Ordering::Relaxed),
            total_blobs_created: self.total_blobs_created.load(Ordering::Relaxed),
            multi_blob_objects: self.multi_blob_objects.load(Ordering::Relaxed),
            write_errors: self.write_errors.load(Ordering::Relaxed),
            header_writes: self.header_writes.load(Ordering::Relaxed),
        }
    }
}

#[derive(Debug, Clone)]
pub struct ObjectWriterStatsSnapshot {
    pub total_objects: u64,
    pub total_bytes_written: u64,
    pub total_blobs_created: u64,
    pub multi_blob_objects: u64,
    pub write_errors: u64,
    pub header_writes: u64,
}

// ─────────────────────────────────────────────────────────────
// Main ObjectWriter
// ─────────────────────────────────────────────────────────────

/// ExoFS object writer
pub struct ObjectWriter;

impl ObjectWriter {
    /// Writes a complete object to disk.
    ///
    /// Pipeline:
    /// 1. Validation
    /// 2. Compute content_hash (Blake3 over all data)
    /// 3. Split into chunks -> write blobs
    /// 4. Write ObjectHeader (HDR-03 + WRITE-02)
    ///
    /// # Parameters
    /// - `object_id`  : object identifier
    /// - `data`       : full content
    /// - `config`     : write configuration
    /// - `alloc_fn`   : disk allocation (n_blocks) -> DiskOffset
    /// - `write_fn`   : physical write (offset, data) -> bytes_written
    /// - `dedup_check`: blob deduplication (BlobId) -> Option<DiskOffset>
    pub fn write_object<AllocFn, WriteFn, DedupFn>(
        object_id: ObjectId,
        data: &[u8],
        config: &ObjectWriterConfig,
        mut alloc_fn: AllocFn,
        mut write_fn: WriteFn,
        dedup_check: DedupFn,
    ) -> ExofsResult<ObjectWriteResult>
    where
        AllocFn: FnMut(u64) -> ExofsResult<DiskOffset>,
        WriteFn: FnMut(DiskOffset, &[u8]) -> ExofsResult<usize>,
        DedupFn: Fn(&BlobId) -> Option<DiskOffset>,
    {
        // ── 1. Validation ─────────────────────────────────────────────
        if data.len() > OBJECT_MAX_SIZE {
            return Err(ExofsError::InvalidSize);
        }

        // ── 2. Content hash (Blake3 over full data) ───────────────────
        let content_hash = blake3_hash(data);

        // ── 3. Split into blobs ───────────────────────────────────────
        let (blobs, mut disk_size) =
            Self::write_blobs(data, config, &mut alloc_fn, &mut write_fn, dedup_check)?;

        let blob_count = blobs.len() as u32;
        let content_size = data.len() as u64;
        let extent_map_offset = if blob_count > 1 {
            let off = Self::write_extent_map(&blobs, |n| alloc_fn(n), |o, buf| write_fn(o, buf))?;
            disk_size = disk_size
                .checked_add(Self::extent_map_disk_size(blobs.len())?)
                .ok_or(ExofsError::Overflow)?;
            off
        } else {
            blobs.first().map(|b| b.offset).unwrap_or(DiskOffset(0))
        };

        // ── 4. Build ObjectWriteResult ────────────────────────────────
        OBJECT_WRITER_STATS
            .total_objects
            .fetch_add(1, Ordering::Relaxed);
        OBJECT_WRITER_STATS
            .total_bytes_written
            .fetch_add(disk_size, Ordering::Relaxed);
        OBJECT_WRITER_STATS
            .total_blobs_created
            .fetch_add(blob_count as u64, Ordering::Relaxed);
        if blob_count > 1 {
            OBJECT_WRITER_STATS
                .multi_blob_objects
                .fetch_add(1, Ordering::Relaxed);
        }
        STORAGE_STATS.add_write(disk_size);

        // ObjectHeader will be written separately via write_header()
        Ok(ObjectWriteResult {
            object_id,
            header_offset: DiskOffset(0),
            extent_map_offset,
            content_size,
            disk_size,
            blob_count,
            epoch: config.epoch,
            blobs,
            content_hash,
        })
    }

    /// Writes the ObjectHeader to disk (separate so blobs can be written first)
    ///
    /// HDR-03: magic + checksum BEFORE payload
    /// WRITE-02: bytes_written verification
    pub fn write_header<AllocFn, WriteFn>(
        result: &ObjectWriteResult,
        config: &ObjectWriterConfig,
        alloc_fn: AllocFn,
        mut write_fn: WriteFn,
    ) -> ExofsResult<DiskOffset>
    where
        AllocFn: FnOnce(u64) -> ExofsResult<DiskOffset>,
        WriteFn: FnMut(DiskOffset, &[u8]) -> ExofsResult<usize>,
    {
        let n_blocks = BlobWriter::size_to_blocks(OBJECT_HEADER_SIZE as u64);
        let offset = alloc_fn(n_blocks)?;

        let mut flags: u8 = 0;
        if result.blob_count == 1 {
            flags |= 0b0000_0001;
        } // inline
        if result.blob_count > 1 {
            flags |= 0b0000_0010;
        } // multi-blob

        let mut hdr = ObjectHeaderDisk {
            magic: OBJECT_HEADER_MAGIC,
            version: OBJECT_FORMAT_VERSION,
            object_type: config.object_type as u8,
            flags,
            _reserved0: 0,
            blob_count: result.blob_count,
            content_size: result.content_size,
            object_id: result.object_id.0,
            epoch: config.epoch.0,
            extent_map_offset: result.extent_map_offset.0,
            content_hash: result.content_hash,
            header_checksum: [0u8; 4],
            _pad1: [0u8; 20],
        };

        // Checksum calculation (HDR-03)
        let raw: [u8; OBJECT_HEADER_SIZE] = hdr.as_bytes();
        let mut raw124 = [0u8; 124];
        raw124.copy_from_slice(&raw[..124]);
        hdr.header_checksum = ObjectHeaderDisk::compute_checksum(&raw124);

        let hdr_bytes = hdr.as_bytes();

        // Write (WRITE-02)
        let written = write_fn(offset, &hdr_bytes)?;
        if written != OBJECT_HEADER_SIZE {
            OBJECT_WRITER_STATS
                .write_errors
                .fetch_add(1, Ordering::Relaxed);
            STORAGE_STATS.inc_io_error();
            return Err(ExofsError::ShortWrite);
        }

        OBJECT_WRITER_STATS
            .header_writes
            .fetch_add(1, Ordering::Relaxed);
        Ok(offset)
    }

    /// Writes the ExtentMap of a multi-blob object to disk
    pub fn write_extent_map<AllocFn, WriteFn>(
        blobs: &[BlobRef],
        alloc_fn: AllocFn,
        mut write_fn: WriteFn,
    ) -> ExofsResult<DiskOffset>
    where
        AllocFn: FnOnce(u64) -> ExofsResult<DiskOffset>,
        WriteFn: FnMut(DiskOffset, &[u8]) -> ExofsResult<usize>,
    {
        if blobs.is_empty() {
            return Err(ExofsError::InvalidArgument);
        }

        // Format: [count: u32 LE][blob_ref: 44B each]
        // blob_ref = [blob_id: 32B][offset: 8B][size: 4B]
        let count = blobs.len();
        let map_size = 4usize
            .checked_add(
                count
                    .checked_mul(OBJECT_BLOB_REF_DISK_SIZE)
                    .ok_or(ExofsError::Overflow)?,
            )
            .ok_or(ExofsError::Overflow)?;

        let n_blocks = BlobWriter::size_to_blocks(map_size as u64);
        let offset = alloc_fn(n_blocks)?;

        let mut buf = Vec::new();
        buf.try_reserve(align_up(DiskOffset(map_size as u64), BLOCK_SIZE as u64)?.0 as usize)
            .map_err(|_| ExofsError::NoMemory)?;

        // count
        buf.extend_from_slice(&(count as u32).to_le_bytes());

        for bref in blobs {
            buf.extend_from_slice(&bref.blob_id.0);
            buf.extend_from_slice(&bref.offset.0.to_le_bytes());
            buf.extend_from_slice(&bref.size.to_le_bytes());
        }

        // Pad to aligned size
        let aligned = align_up(DiskOffset(buf.len() as u64), BLOCK_SIZE as u64)?.0 as usize;
        buf.resize(aligned, 0u8);

        // Write (WRITE-02)
        let written = write_fn(offset, &buf)?;
        if written != buf.len() {
            STORAGE_STATS.inc_io_error();
            return Err(ExofsError::ShortWrite);
        }

        Ok(offset)
    }

    // ── Splitting and writing blobs ──────────────────────────────────

    fn write_blobs<AllocFn, WriteFn, DedupFn>(
        data: &[u8],
        config: &ObjectWriterConfig,
        mut alloc_fn: AllocFn,
        mut write_fn: WriteFn,
        dedup_check: DedupFn,
    ) -> ExofsResult<(Vec<BlobRef>, u64)>
    where
        AllocFn: FnMut(u64) -> ExofsResult<DiskOffset>,
        WriteFn: FnMut(DiskOffset, &[u8]) -> ExofsResult<usize>,
        DedupFn: Fn(&BlobId) -> Option<DiskOffset>,
    {
        let chunk_size = config.blob_chunk_size;
        let n_chunks = (data.len() + chunk_size - 1) / chunk_size;
        if n_chunks > OBJECT_MAX_BLOBS {
            return Err(ExofsError::InvalidSize);
        }

        let mut refs = Vec::new();
        refs.try_reserve(n_chunks)
            .map_err(|_| ExofsError::NoMemory)?;

        let mut total_disk = 0u64;
        let mut chunk_idx = 0u32;

        let blob_cfg = BlobWriterConfig {
            forced_algo: config.forced_algo,
            hint: config.compression_hint,
            dedup_enabled: config.dedup_enabled,
            verify_after_write: false,
            epoch: config.epoch,
        };

        let mut pos = 0;
        while pos < data.len() {
            let end = (pos + chunk_size).min(data.len());
            let chunk = &data[pos..end];

            let blob_id = compute_blob_id(chunk);
            let dedup_ref = dedup_check(&blob_id);

            let res = BlobWriter::write_blob(
                chunk,
                &blob_cfg,
                |n| alloc_fn(n),
                |off, buf| write_fn(off, buf),
                |_id| dedup_ref,
            )?;

            total_disk = total_disk
                .checked_add(res.disk_size)
                .ok_or(ExofsError::Overflow)?;

            refs.try_reserve(1).map_err(|_| ExofsError::NoMemory)?;
            refs.push(BlobRef {
                blob_id: res.blob_id,
                offset: res.offset,
                size: chunk.len() as u32,
                chunk_index: chunk_idx,
            });

            chunk_idx = chunk_idx.saturating_add(1);
            pos = end;
        }

        Ok((refs, total_disk))
    }

    fn extent_map_disk_size(blob_count: usize) -> ExofsResult<u64> {
        let bytes = 4usize
            .checked_add(
                blob_count
                    .checked_mul(OBJECT_BLOB_REF_DISK_SIZE)
                    .ok_or(ExofsError::Overflow)?,
            )
            .ok_or(ExofsError::Overflow)?;
        align_up(DiskOffset(bytes as u64), BLOCK_SIZE as u64).map(|offset| offset.0)
    }
}

// ─────────────────────────────────────────────────────────────
// UpdateObjectWriter — partial update
// ─────────────────────────────────────────────────────────────

/// Describes a partial modification of an object
#[derive(Debug)]
pub struct ObjectPatch {
    /// Offset in the object (logical, in bytes)
    pub logical_offset: u64,
    /// New data
    pub data: Vec<u8>,
}

/// Result of a partial update
#[derive(Debug)]
pub struct ObjectPatchResult {
    pub new_content_hash: [u8; 32],
    pub blobs_rewritten: u32,
    pub bytes_changed: u64,
}

/// Applies patches to the chunks of an existing object
pub struct UpdateObjectWriter;

impl UpdateObjectWriter {
    /// Rewrites chunks affected by a patch
    pub fn apply_patch<RewriteFn>(
        patch: &ObjectPatch,
        _old_blobs: &[BlobRef],
        chunk_size: usize,
        full_data: &mut Vec<u8>,
        rewrite_fn: RewriteFn,
    ) -> ExofsResult<ObjectPatchResult>
    where
        RewriteFn: Fn(u32, &[u8]) -> ExofsResult<BlobWriteResult>,
    {
        if patch
            .logical_offset
            .checked_add(patch.data.len() as u64)
            .is_none()
        {
            return Err(ExofsError::Overflow);
        }

        let patch_end = (patch.logical_offset as usize)
            .checked_add(patch.data.len())
            .ok_or(ExofsError::Overflow)?;

        if patch_end > full_data.len() {
            return Err(ExofsError::InvalidArgument);
        }

        // Apply the patch in memory
        full_data[patch.logical_offset as usize..patch_end].copy_from_slice(&patch.data);

        // Identify affected chunks
        let first_chunk = patch.logical_offset as usize / chunk_size;
        let last_chunk = (patch_end - 1) / chunk_size;

        let mut rewritten = 0u32;

        for chunk_idx in first_chunk..=last_chunk {
            let start = chunk_idx * chunk_size;
            let end = ((chunk_idx + 1) * chunk_size).min(full_data.len());
            let chunk_data = &full_data[start..end];

            let _ = rewrite_fn(chunk_idx as u32, chunk_data)?;
            rewritten = rewritten.saturating_add(1);
        }

        let new_hash = blake3_hash(full_data);

        Ok(ObjectPatchResult {
            new_content_hash: new_hash,
            blobs_rewritten: rewritten,
            bytes_changed: patch.data.len() as u64,
        })
    }
}

// ─────────────────────────────────────────────────────────────
// Pre-write verification
// ─────────────────────────────────────────────────────────────

/// Validates configuration before writing an object
pub fn validate_object_write(data_len: usize, config: &ObjectWriterConfig) -> ExofsResult<()> {
    if data_len == 0 {
        return Err(ExofsError::InvalidArgument);
    }
    if data_len > OBJECT_MAX_SIZE {
        return Err(ExofsError::InvalidSize);
    }
    if config.blob_chunk_size == 0 || config.blob_chunk_size > OBJECT_MAX_SIZE {
        return Err(ExofsError::InvalidArgument);
    }
    let n_chunks = (data_len + config.blob_chunk_size - 1) / config.blob_chunk_size;
    if n_chunks > OBJECT_MAX_BLOBS {
        return Err(ExofsError::InvalidArgument);
    }
    Ok(())
}

// ─────────────────────────────────────────────────────────────
// Unit tests
// ─────────────────────────────────────────────────────────────

#[cfg(test)]
use crate::fs::exofs::test_support::TestUnwrapExt;
#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    fn make_object_id(n: u8) -> ObjectId {
        ObjectId([n; 32])
    }

    fn make_disk(size: usize) -> Vec<u8> {
        vec![0u8; size]
    }

    #[test]
    fn object_header_size_constant() {
        assert_eq!(core::mem::size_of::<ObjectHeaderDisk>(), OBJECT_HEADER_SIZE);
    }

    #[test]
    fn object_header_checksum_roundtrip() {
        let mut hdr = ObjectHeaderDisk {
            magic: OBJECT_HEADER_MAGIC,
            version: OBJECT_FORMAT_VERSION,
            object_type: ObjectType::Regular as u8,
            flags: 0,
            _reserved0: 0,
            blob_count: 1,
            content_size: 512,
            object_id: [0xAB; 32],
            epoch: 42,
            extent_map_offset: 0,
            content_hash: [0u8; 32],
            header_checksum: [0u8; 4],
            _pad1: [0u8; 20],
        };
        let raw = hdr.as_bytes();
        let mut raw124 = [0u8; 124];
        raw124.copy_from_slice(&raw[..124]);
        hdr.header_checksum = ObjectHeaderDisk::compute_checksum(&raw124);
        assert!(hdr.verify_checksum());
    }

    #[test]
    fn write_object_single_chunk() {
        let oid = make_object_id(0x01);
        let data = vec![0xDE_u8; 256];
        let config = ObjectWriterConfig::new(EpochId(1))
            .no_dedup()
            .with_chunk_size(512 * 1024);

        validate_object_write(data.len(), &config).test_unwrap();

        let mut disk = make_disk(65536);
        let mut alloc_off = 0u64;

        let result = ObjectWriter::write_object(
            oid,
            &data,
            &config,
            |n| {
                let o = DiskOffset(alloc_off);
                alloc_off += n * BLOCK_SIZE as u64;
                Ok(o)
            },
            |off, buf| {
                let s = off.0 as usize;
                if s + buf.len() <= disk.len() {
                    disk[s..s + buf.len()].copy_from_slice(buf);
                }
                Ok(buf.len())
            },
            |_| None,
        )
        .test_unwrap();

        assert_eq!(result.blob_count, 1);
        assert_eq!(result.content_size, data.len() as u64);
        assert!(!result.blobs.is_empty());
    }

    #[test]
    fn write_object_multi_chunk() {
        let oid = make_object_id(0x02);
        let data = vec![0xAB_u8; OBJECT_BLOB_CHUNK * 3 + 100];
        let config = ObjectWriterConfig::new(EpochId(2))
            .no_dedup()
            .with_chunk_size(OBJECT_BLOB_CHUNK);

        let mut disk = make_disk(8 * 1024 * 1024);
        let mut off = 0u64;

        let result = ObjectWriter::write_object(
            oid,
            &data,
            &config,
            |n| {
                let o = DiskOffset(off);
                off += n * BLOCK_SIZE as u64;
                Ok(o)
            },
            |o, buf| {
                let s = o.0 as usize;
                if s + buf.len() <= disk.len() {
                    disk[s..s + buf.len()].copy_from_slice(buf);
                }
                Ok(buf.len())
            },
            |_| None,
        )
        .test_unwrap();

        assert_eq!(result.blob_count, 4);
        OBJECT_WRITER_STATS
            .multi_blob_objects
            .load(Ordering::Relaxed);
    }

    #[test]
    fn write_header_checksum_valid() {
        let oid = make_object_id(0x03);
        let data = vec![0x55_u8; 512];
        let config = ObjectWriterConfig::new(EpochId(3)).no_dedup();
        let mut disk = make_disk(65536);
        let mut off = 0u64;

        let result = ObjectWriter::write_object(
            oid,
            &data,
            &config,
            |n| {
                let o = DiskOffset(off);
                off += n * BLOCK_SIZE as u64;
                Ok(o)
            },
            |o, buf| {
                let s = o.0 as usize;
                if s + buf.len() <= disk.len() {
                    disk[s..s + buf.len()].copy_from_slice(buf);
                }
                Ok(buf.len())
            },
            |_| None,
        )
        .test_unwrap();

        let hdr_offset = ObjectWriter::write_header(
            &result,
            &config,
            |n| {
                let o = DiskOffset(off);
                off += n * BLOCK_SIZE as u64;
                Ok(o)
            },
            |o, buf| {
                let s = o.0 as usize;
                if s + buf.len() <= disk.len() {
                    disk[s..s + buf.len()].copy_from_slice(buf);
                }
                Ok(buf.len())
            },
        )
        .test_unwrap();

        // Verify on-disk header
        let raw = &disk[hdr_offset.0 as usize..hdr_offset.0 as usize + OBJECT_HEADER_SIZE];
        // SAFETY: data validity verified by the guards above.
        let hdr = ObjectHeaderDisk::from_bytes(raw).test_unwrap();
        assert_eq!(hdr.magic, OBJECT_HEADER_MAGIC);
        assert!(hdr.verify_checksum());
    }

    #[test]
    fn extent_map_written_and_parseable() {
        let blobs = vec![
            BlobRef {
                blob_id: BlobId([0xAA; 32]),
                offset: DiskOffset(4096),
                size: 512,
                chunk_index: 0,
            },
            BlobRef {
                blob_id: BlobId([0xBB; 32]),
                offset: DiskOffset(8192),
                size: 512,
                chunk_index: 1,
            },
        ];
        let mut disk = make_disk(65536);
        let mut off = 0u64;

        let emap_off = ObjectWriter::write_extent_map(
            &blobs,
            |n| {
                let o = DiskOffset(off);
                off += n * BLOCK_SIZE as u64;
                Ok(o)
            },
            |o, buf| {
                let s = o.0 as usize;
                if s + buf.len() <= disk.len() {
                    disk[s..s + buf.len()].copy_from_slice(buf);
                }
                Ok(buf.len())
            },
        )
        .test_unwrap();

        // Parse count
        let s = emap_off.0 as usize;
        let count = u32::from_le_bytes([disk[s], disk[s + 1], disk[s + 2], disk[s + 3]]);
        assert_eq!(count, 2);
    }

    #[test]
    fn validate_rejects_too_large() {
        let config = ObjectWriterConfig::default();
        let r = validate_object_write(OBJECT_MAX_SIZE + 1, &config);
        assert!(matches!(r, Err(ExofsError::InvalidSize)));
    }
}
