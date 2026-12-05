//! blob_writer.rs — Complete ExoFS blob writing pipeline
//!
//! Pipeline: raw_data -> BlobId(Blake3) -> dedup -> compression -> encryption(XChaCha20) -> checksum -> disk
//!
//! Spec rules:
//!   HASH-02  : BlobId computed on RAW data, BEFORE any compression
//!   WRITE-02 : verify bytes_written == expected after each write
//!   HDR-03   : BlobHeader header with magic + checksum BEFORE payload
//!   OOM-02   : try_reserve(1) before every Vec::push
//!   ARITH-02 : checked_add/mul for all arithmetic

extern crate alloc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};

use crate::fs::exofs::core::blob_id::compute_blob_id;
use crate::fs::exofs::core::{BlobId, DiskOffset, EpochId, ExofsError, ExofsResult};
use crate::fs::exofs::crypto::key_derivation::KeyDerivation;
use crate::fs::exofs::crypto::secret_writer::SecretWriter;
use crate::fs::exofs::storage::compression_choice::{
    choose_compression, CompressionType, ContentHint,
};
use crate::fs::exofs::storage::compression_writer::CompressWriter;
use crate::fs::exofs::storage::layout::{align_up, BLOCK_SIZE};
use crate::fs::exofs::storage::storage_stats::STORAGE_STATS;

// ─────────────────────────────────────────────────────────────
// Constants
// ─────────────────────────────────────────────────────────────

/// On-disk blob header magic number: "EXBL"
pub const BLOB_HEADER_MAGIC: u32 = 0x4558_424C;

/// Fixed size of the blob header: 64 bytes (8-byte aligned)
pub const BLOB_HEADER_SIZE: usize = 64;

/// Current format version
pub const BLOB_FORMAT_VERSION: u8 = 1;

/// Minimum size to trigger compression
const COMPRESS_MIN_BYTES: usize = 256;

/// Maximum size of a blob (512 MiB)
pub const BLOB_MAX_SIZE: usize = 512 * 1024 * 1024;

/// Header flag: encrypted payload.
const BLOB_FLAG_ENCRYPTED: u8 = 0b0000_0100;

// ─────────────────────────────────────────────────────────────
// On-disk structures (repr C, no AtomicXxx — ONDISK-03)
// ─────────────────────────────────────────────────────────────

/// Blob header stored on disk (BLOB_HEADER_SIZE = 64B)
#[repr(C)]
#[derive(Clone, Copy)]
pub struct BlobHeaderDisk {
    /// Magic "EXBL"
    pub magic: u32,
    /// Format version
    pub version: u8,
    /// Compression algorithm (0=None, 1=Lz4, 2=Zstd)
    pub compression_algo: u8,
    /// Flags (bit0 = dedup_hit, bit1 = checksum present)
    pub flags: u8,
    /// Reserved
    pub _reserved0: u8,
    /// Original size (before compression)
    pub original_size: u32,
    /// Stored size (after compression)
    pub stored_size: u32,
    /// Creation epoch
    pub epoch: u64,
    /// BlobId (Blake3 over RAW data — HASH-02)
    pub blob_id: [u8; 32],
    /// Checksum of THIS header (Blake3 over the first 56 bytes)
    pub header_checksum: [u8; 4],
    /// Reserved to keep a deterministic 64-byte on-disk format.
    pub _reserved1: [u8; 4],
}

const _: () = assert!(
    core::mem::size_of::<BlobHeaderDisk>() == BLOB_HEADER_SIZE,
    "BlobHeaderDisk doit faire exactement 64 octets"
);

impl BlobHeaderDisk {
    /// Verifies the header checksum (HDR-03)
    pub fn verify_header_checksum(&self) -> bool {
        let raw = self.as_bytes();
        let mut raw60 = [0u8; 60];
        raw60.copy_from_slice(&raw[..60]);
        raw60[56..60].fill(0);
        // Checksum = first 4 bytes of Blake3 over the first 60 bytes
        let h = crate::fs::exofs::core::blob_id::blake3_hash(&raw60);
        self.header_checksum == [h[0], h[1], h[2], h[3]]
    }

    /// Computes the header checksum
    pub fn compute_header_checksum(raw60: &[u8; 60]) -> [u8; 4] {
        let h = crate::fs::exofs::core::blob_id::blake3_hash(raw60);
        [h[0], h[1], h[2], h[3]]
    }

    /// Serializes the header into its canonical on-disk representation.
    fn as_bytes(&self) -> [u8; BLOB_HEADER_SIZE] {
        let mut raw = [0u8; BLOB_HEADER_SIZE];
        raw[0..4].copy_from_slice(&self.magic.to_le_bytes());
        raw[4] = self.version;
        raw[5] = self.compression_algo;
        raw[6] = self.flags;
        raw[7] = self._reserved0;
        raw[8..12].copy_from_slice(&self.original_size.to_le_bytes());
        raw[12..16].copy_from_slice(&self.stored_size.to_le_bytes());
        raw[16..24].copy_from_slice(&self.epoch.to_le_bytes());
        raw[24..56].copy_from_slice(&self.blob_id);
        raw[56..60].copy_from_slice(&self.header_checksum);
        raw[60..64].copy_from_slice(&self._reserved1);
        raw
    }

    /// Deserializes a blob header from its on-disk representation.
    pub fn from_bytes(raw: &[u8]) -> ExofsResult<Self> {
        if raw.len() < BLOB_HEADER_SIZE {
            return Err(ExofsError::InvalidSize);
        }

        let mut blob_id = [0u8; 32];
        blob_id.copy_from_slice(&raw[24..56]);
        let mut header_checksum = [0u8; 4];
        header_checksum.copy_from_slice(&raw[56..60]);
        let mut reserved1 = [0u8; 4];
        reserved1.copy_from_slice(&raw[60..64]);

        Ok(Self {
            magic: u32::from_le_bytes(
                raw[0..4]
                    .try_into()
                    .map_err(|_| ExofsError::CorruptedStructure)?,
            ),
            version: raw[4],
            compression_algo: raw[5],
            flags: raw[6],
            _reserved0: raw[7],
            original_size: u32::from_le_bytes(
                raw[8..12]
                    .try_into()
                    .map_err(|_| ExofsError::CorruptedStructure)?,
            ),
            stored_size: u32::from_le_bytes(
                raw[12..16]
                    .try_into()
                    .map_err(|_| ExofsError::CorruptedStructure)?,
            ),
            epoch: u64::from_le_bytes(
                raw[16..24]
                    .try_into()
                    .map_err(|_| ExofsError::CorruptedStructure)?,
            ),
            blob_id,
            header_checksum,
            _reserved1: reserved1,
        })
    }
}

// ─────────────────────────────────────────────────────────────
// Writer configuration
// ─────────────────────────────────────────────────────────────

/// Configuration for writing a blob
#[derive(Clone)]
pub struct BlobWriterConfig {
    /// Forced compression algorithm (None = auto-detect)
    pub forced_algo: Option<CompressionType>,
    /// Content hint for auto-detection
    pub hint: ContentHint,
    /// Enable deduplication
    pub dedup_enabled: bool,
    /// Verify integrity after write (read-back)
    pub verify_after_write: bool,
    /// Current epoch
    pub epoch: EpochId,
}

impl Default for BlobWriterConfig {
    fn default() -> Self {
        Self {
            forced_algo: None,
            hint: ContentHint::Unknown,
            dedup_enabled: true,
            verify_after_write: false,
            epoch: EpochId(0),
        }
    }
}

impl BlobWriterConfig {
    pub fn new(epoch: EpochId) -> Self {
        Self {
            epoch,
            ..Default::default()
        }
    }

    pub fn with_algo(mut self, algo: CompressionType) -> Self {
        self.forced_algo = Some(algo);
        self
    }

    pub fn with_hint(mut self, hint: ContentHint) -> Self {
        self.hint = hint;
        self
    }

    pub fn no_dedup(mut self) -> Self {
        self.dedup_enabled = false;
        self
    }

    pub fn verify(mut self) -> Self {
        self.verify_after_write = true;
        self
    }
}

// ─────────────────────────────────────────────────────────────
// Write result
// ─────────────────────────────────────────────────────────────

/// Result of a blob write
#[derive(Debug, Clone)]
pub struct BlobWriteResult {
    /// Identifier computed over RAW data (HASH-02)
    pub blob_id: BlobId,
    /// Disk offset where the blob is stored
    pub offset: DiskOffset,
    /// Total size occupied on disk (header + payload)
    pub disk_size: u64,
    /// Original size (before compression)
    pub original_size: u64,
    /// Stored size (after compression)
    pub stored_size: u64,
    /// Compression algorithm actually used
    pub algo: CompressionType,
    /// True if an identical blob already existed (dedup)
    pub dedup_hit: bool,
    /// Write epoch
    pub epoch: EpochId,
    /// Number of physical blocks occupied
    pub blocks_used: u64,
}

impl BlobWriteResult {
    /// Compression ratio (0.0 = no compression, 1.0 = fully compressed)
    pub fn compression_ratio(&self) -> f32 {
        if self.original_size == 0 {
            return 0.0;
        }
        1.0 - (self.stored_size as f32 / self.original_size as f32)
    }

    /// Storage efficiency percentage
    pub fn storage_efficiency_pct(&self) -> u64 {
        if self.original_size == 0 {
            return 0;
        }
        let ratio = self.stored_size.saturating_mul(100) / self.original_size;
        100u64.saturating_sub(ratio)
    }
}

// ─────────────────────────────────────────────────────────────
// Internal write context
// ─────────────────────────────────────────────────────────────

/// Intermediate context after compression
struct WriteContext {
    #[allow(dead_code)]
    blob_id: BlobId,
    original_size: u32,
    stored_size: u32,
    algo: CompressionType,
    payload: Vec<u8>,
    encrypted: bool,
}

// ─────────────────────────────────────────────────────────────
// Global writer statistics
// ─────────────────────────────────────────────────────────────

/// Internal counters for BlobWriter (thread-safe)
pub struct BlobWriterStats {
    pub total_writes: AtomicU64,
    pub total_bytes_raw: AtomicU64,
    pub total_bytes_stored: AtomicU64,
    pub dedup_hits: AtomicU64,
    pub compress_ops: AtomicU64,
    pub write_errors: AtomicU64,
    pub header_writes: AtomicU64,
}

/// Global instance
pub static BLOB_WRITER_STATS: BlobWriterStats = BlobWriterStats {
    total_writes: AtomicU64::new(0),
    total_bytes_raw: AtomicU64::new(0),
    total_bytes_stored: AtomicU64::new(0),
    dedup_hits: AtomicU64::new(0),
    compress_ops: AtomicU64::new(0),
    write_errors: AtomicU64::new(0),
    header_writes: AtomicU64::new(0),
};

impl BlobWriterStats {
    pub fn snapshot(&self) -> BlobWriterStatsSnapshot {
        BlobWriterStatsSnapshot {
            total_writes: self.total_writes.load(Ordering::Relaxed),
            total_bytes_raw: self.total_bytes_raw.load(Ordering::Relaxed),
            total_bytes_stored: self.total_bytes_stored.load(Ordering::Relaxed),
            dedup_hits: self.dedup_hits.load(Ordering::Relaxed),
            compress_ops: self.compress_ops.load(Ordering::Relaxed),
            write_errors: self.write_errors.load(Ordering::Relaxed),
            header_writes: self.header_writes.load(Ordering::Relaxed),
        }
    }
}

#[derive(Debug, Clone)]
pub struct BlobWriterStatsSnapshot {
    pub total_writes: u64,
    pub total_bytes_raw: u64,
    pub total_bytes_stored: u64,
    pub dedup_hits: u64,
    pub compress_ops: u64,
    pub write_errors: u64,
    pub header_writes: u64,
}

// ─────────────────────────────────────────────────────────────
// Main BlobWriter
// ─────────────────────────────────────────────────────────────

/// ExoFS blob writer — complete pipeline
///
/// Usage:
/// ```no_run
/// let result = BlobWriter::write_blob(data, &config, alloc_fn, write_fn)?;
/// ```
pub struct BlobWriter;

impl BlobWriter {
    /// Main entry point: writes a complete blob to disk.
    ///
    /// Pipeline (in order):
    /// 1. Input validation
    /// 2. BlobId computation on RAW data (HASH-02)
    /// 3. Deduplication check
    /// 4. Compression selection and application
    /// 5. Header construction and write (HDR-03)
    /// 6. Compressed payload write (WRITE-02)
    /// 7. Statistics update
    ///
    /// # Parameters
    /// - `data`: raw blob data
    /// - `config`: write configuration
    /// - `alloc_fn`: allocation function -> (`offset`, `size_in_blocks`)
    /// - `write_fn`: physical write function -> `bytes_written`
    /// - `dedup_check`: checks whether BlobId is already present -> Option<DiskOffset>
    pub fn write_blob<AllocFn, WriteFn, DedupFn>(
        data: &[u8],
        config: &BlobWriterConfig,
        alloc_fn: AllocFn,
        write_fn: WriteFn,
        dedup_check: DedupFn,
    ) -> ExofsResult<BlobWriteResult>
    where
        AllocFn: FnOnce(u64) -> ExofsResult<DiskOffset>,
        WriteFn: FnMut(DiskOffset, &[u8]) -> ExofsResult<usize>,
        DedupFn: FnOnce(&BlobId) -> Option<DiskOffset>,
    {
        // ── 1. Validation ─────────────────────────────────────────────
        // Empty objects are represented without a disk blob. Do not let the
        // encrypted blob pipeline manufacture an incidental zero-length blob.
        if data.is_empty() {
            return Err(ExofsError::InvalidArgument);
        }
        if data.len() > BLOB_MAX_SIZE {
            return Err(ExofsError::InvalidSize);
        }

        // ── 2. BlobId over RAW data — HASH-02 ─────────────────────────
        let blob_id = compute_blob_id(data);

        // ── 3. Deduplication ──────────────────────────────────────────
        if config.dedup_enabled {
            if let Some(existing_offset) = dedup_check(&blob_id) {
                BLOB_WRITER_STATS.dedup_hits.fetch_add(1, Ordering::Relaxed);
                STORAGE_STATS.inc_dedup_hit(data.len() as u64);
                let n_blocks = Self::size_to_blocks(
                    BLOB_HEADER_SIZE
                        .checked_add(data.len())
                        .ok_or(ExofsError::Overflow)? as u64,
                );
                return Ok(BlobWriteResult {
                    blob_id,
                    offset: existing_offset,
                    disk_size: n_blocks.saturating_mul(BLOCK_SIZE as u64),
                    original_size: data.len() as u64,
                    stored_size: data.len() as u64,
                    algo: CompressionType::None,
                    dedup_hit: true,
                    epoch: config.epoch,
                    blocks_used: n_blocks,
                });
            }
            STORAGE_STATS.inc_dedup_miss();
        }

        // ── 4. Compression ────────────────────────────────────────────
        let ctx = Self::compress_data(data, config)?;

        // ── 5 + 6. Allocation + write ─────────────────────────────────
        let result = Self::write_to_disk(ctx, blob_id, config, alloc_fn, write_fn)?;

        // ── 7. Statistics ─────────────────────────────────────────────
        BLOB_WRITER_STATS
            .total_writes
            .fetch_add(1, Ordering::Relaxed);
        BLOB_WRITER_STATS
            .total_bytes_raw
            .fetch_add(result.original_size, Ordering::Relaxed);
        BLOB_WRITER_STATS
            .total_bytes_stored
            .fetch_add(result.stored_size, Ordering::Relaxed);
        STORAGE_STATS.add_write(result.disk_size);
        STORAGE_STATS.inc_blob_created();

        Ok(result)
    }

    // ── Compression step ────────────────────────────────────────────────

    fn compress_data(data: &[u8], config: &BlobWriterConfig) -> ExofsResult<WriteContext> {
        // Compute BlobId BEFORE compression (HASH-02)
        let blob_id = compute_blob_id(data);
        let original_size = data.len() as u32;

        // Algorithm selection
        let algo = if let Some(forced) = config.forced_algo {
            forced
        } else if data.len() < COMPRESS_MIN_BYTES {
            CompressionType::None
        } else {
            choose_compression(data, config.hint).algorithm
        };

        let (payload, effective_algo) = if algo == CompressionType::None {
            // No compression: direct copy
            let mut v = Vec::new();
            v.try_reserve(data.len())
                .map_err(|_| ExofsError::NoMemory)?;
            v.extend_from_slice(data);
            (v, CompressionType::None)
        } else {
            // Compression
            BLOB_WRITER_STATS
                .compress_ops
                .fetch_add(1, Ordering::Relaxed);
            STORAGE_STATS.inc_compress_op();
            STORAGE_STATS.add_compress_bytes_in(data.len() as u64);

            let compressed = CompressWriter::new(algo).compress(data)?;

            // Use compression only if it reduces size
            if compressed.len() < data.len() {
                STORAGE_STATS.add_compress_bytes_out(compressed.len() as u64);
                (compressed.data, algo)
            } else {
                // Ineffective compression -> store raw
                let mut v = Vec::new();
                v.try_reserve(data.len())
                    .map_err(|_| ExofsError::NoMemory)?;
                v.extend_from_slice(data);
                STORAGE_STATS.add_compress_bytes_out(data.len() as u64);
                (v, CompressionType::None)
            }
        };

        // CRYPTO-02: encrypt AFTER compression, BEFORE disk write
        // if a volume key is installed. Without a volume key
        // (unencrypted disk), the blob is stored in plaintext with encrypted = false.
        let (encrypted_payload, is_encrypted) =
            if crate::fs::exofs::crypto::volume_secret::volume_key().is_some() {
                (Self::encrypt_payload(&blob_id, &payload)?, true)
            } else {
                (payload, false)
            };
        let stored_size = encrypted_payload.len() as u32;

        Ok(WriteContext {
            blob_id,
            original_size,
            stored_size,
            algo: effective_algo,
            payload: encrypted_payload,
            encrypted: is_encrypted,
        })
    }

    fn derive_blob_payload_key(blob_id: &BlobId) -> ExofsResult<[u8; 32]> {
        // FIX-F2: the key MUST incorporate a PERSISTENT volume secret, not
        // just the public BlobId (otherwise the key can be computed by anyone
        // knowing the content/path). Without an installed volume key, we REFUSE
        // to encrypt — no false security.
        let vk = crate::fs::exofs::crypto::volume_secret::volume_key()
            .ok_or(ExofsError::PermissionDenied)?;
        // HKDF-BLAKE3: ikm = volume key (secret), salt = blob_id (per-blob
        // uniqueness), context = domain separation. An attacker without `vk`
        // cannot reconstruct the key even knowing the BlobId.
        let dk = KeyDerivation::derive_key(&vk, &blob_id.0, b"exofs-blob-payload-key-v2")?;
        Ok(*dk.as_bytes())
    }

    fn encrypt_payload(blob_id: &BlobId, payload: &[u8]) -> ExofsResult<Vec<u8>> {
        let key = Self::derive_blob_payload_key(blob_id)?;
        SecretWriter::new(&key).encrypt(payload)
    }

    /// Derives the key used to encrypt a blob's payload.
    ///
    /// Exposed for symmetry with the read pipeline (`BlobReader`).
    pub(crate) fn payload_key_for(blob_id: &BlobId) -> ExofsResult<[u8; 32]> {
        Self::derive_blob_payload_key(blob_id)
    }

    // ── Disk write step ─────────────────────────────────────────────────

    fn write_to_disk<AllocFn, WriteFn>(
        ctx: WriteContext,
        blob_id: BlobId,
        config: &BlobWriterConfig,
        alloc_fn: AllocFn,
        mut write_fn: WriteFn,
    ) -> ExofsResult<BlobWriteResult>
    where
        AllocFn: FnOnce(u64) -> ExofsResult<DiskOffset>,
        WriteFn: FnMut(DiskOffset, &[u8]) -> ExofsResult<usize>,
    {
        // Total size to allocate (header + payload aligned to BLOCK_SIZE)
        let total_raw = BLOB_HEADER_SIZE
            .checked_add(ctx.payload.len())
            .ok_or(ExofsError::Overflow)?;
        let total_aligned = align_up(DiskOffset(total_raw as u64), BLOCK_SIZE as u64)?.0;
        let n_blocks = Self::size_to_blocks(total_aligned);

        // Allocation
        let base_offset = alloc_fn(n_blocks)?;

        // Build header (HDR-03)
        let header = Self::build_header(&ctx, blob_id, config)?;
        let hdr_bytes = header.as_bytes();

        // Write header (WRITE-02)
        let written_hdr = write_fn(base_offset, &hdr_bytes)?;
        if written_hdr != BLOB_HEADER_SIZE {
            BLOB_WRITER_STATS
                .write_errors
                .fetch_add(1, Ordering::Relaxed);
            STORAGE_STATS.inc_io_error();
            return Err(ExofsError::ShortWrite);
        }
        BLOB_WRITER_STATS
            .header_writes
            .fetch_add(1, Ordering::Relaxed);

        // Payload offset = base + BLOB_HEADER_SIZE
        let payload_offset = DiskOffset(
            base_offset
                .0
                .checked_add(BLOB_HEADER_SIZE as u64)
                .ok_or(ExofsError::Overflow)?,
        );

        // Write payload (WRITE-02)
        let written_payload = write_fn(payload_offset, &ctx.payload)?;
        if written_payload != ctx.payload.len() {
            BLOB_WRITER_STATS
                .write_errors
                .fetch_add(1, Ordering::Relaxed);
            STORAGE_STATS.inc_io_error();
            return Err(ExofsError::ShortWrite);
        }

        let disk_size = total_aligned;
        let original_size = ctx.original_size as u64;
        let stored_size = ctx.stored_size as u64;
        let algo = ctx.algo;

        Ok(BlobWriteResult {
            blob_id,
            offset: base_offset,
            disk_size,
            original_size,
            stored_size,
            algo,
            dedup_hit: false,
            epoch: config.epoch,
            blocks_used: n_blocks,
        })
    }

    // ── Header construction (HDR-03) ───────────────────────────────────

    fn build_header(
        ctx: &WriteContext,
        blob_id: BlobId,
        config: &BlobWriterConfig,
    ) -> ExofsResult<BlobHeaderDisk> {
        let algo_byte: u8 = match ctx.algo {
            CompressionType::None => 0,
            CompressionType::Lz4 => 1,
            CompressionType::Zstd => 2,
        };

        let mut flags: u8 = 0b0000_0011; // checksum present, dedup possible
        if ctx.encrypted {
            flags |= BLOB_FLAG_ENCRYPTED;
        }
        let epoch = config.epoch.0;

        // Build the first 60 bytes for the header checksum
        let mut hdr = BlobHeaderDisk {
            magic: BLOB_HEADER_MAGIC,
            version: BLOB_FORMAT_VERSION,
            compression_algo: algo_byte,
            flags,
            _reserved0: 0,
            original_size: ctx.original_size,
            stored_size: ctx.stored_size,
            epoch,
            blob_id: blob_id.0,
            header_checksum: [0u8; 4],
            _reserved1: [0u8; 4],
        };

        // Compute checksum over the first 60 bytes (before injection)
        let raw = hdr.as_bytes();
        let mut raw60 = [0u8; 60];
        raw60.copy_from_slice(&raw[..60]);
        raw60[56..60].fill(0);
        hdr.header_checksum = BlobHeaderDisk::compute_header_checksum(&raw60);

        Ok(hdr)
    }

    // ── Utilities ───────────────────────────────────────────────────────

    /// Converts a size into a number of blocks (rounded up)
    #[inline]
    pub fn size_to_blocks(size: u64) -> u64 {
        let bs = BLOCK_SIZE as u64;
        size.checked_add(bs - 1).unwrap_or(u64::MAX) / bs
    }

    /// Total size of a blob on disk given an original size
    pub fn disk_size_for(original_size: usize) -> u64 {
        let total = BLOB_HEADER_SIZE.saturating_add(original_size);
        align_up(DiskOffset(total as u64), BLOCK_SIZE as u64)
            .map(|d| d.0)
            .unwrap_or(u64::MAX)
    }
}

// ─────────────────────────────────────────────────────────────
// BatchBlobWriter — optimized multiple write
// ─────────────────────────────────────────────────────────────

/// Result for a blob in a batch
#[derive(Debug)]
pub struct BatchBlobResult {
    pub index: usize,
    pub result: ExofsResult<BlobWriteResult>,
}

/// Batch blob writer (to reduce disk round-trips)
pub struct BatchBlobWriter {
    config: BlobWriterConfig,
    pending: Vec<(usize, Vec<u8>)>,
    results: Vec<BatchBlobResult>,
}

impl BatchBlobWriter {
    pub fn new(config: BlobWriterConfig) -> Self {
        Self {
            config,
            pending: Vec::new(),
            results: Vec::new(),
        }
    }

    /// Adds a blob to the batch
    pub fn add(&mut self, index: usize, data: &[u8]) -> ExofsResult<()> {
        if data.len() > BLOB_MAX_SIZE {
            return Err(ExofsError::InvalidSize);
        }
        let mut v = Vec::new();
        v.try_reserve(data.len())
            .map_err(|_| ExofsError::NoMemory)?;
        v.extend_from_slice(data);
        self.pending
            .try_reserve(1)
            .map_err(|_| ExofsError::NoMemory)?;
        self.pending.push((index, v));
        Ok(())
    }

    /// Submits all pending blobs
    pub fn flush<AllocFn, WriteFn, DedupFn>(
        &mut self,
        mut alloc_fn: AllocFn,
        mut write_fn: WriteFn,
        mut dedup_check: DedupFn,
    ) -> ExofsResult<&[BatchBlobResult]>
    where
        AllocFn: FnMut(u64) -> ExofsResult<DiskOffset>,
        WriteFn: FnMut(DiskOffset, &[u8]) -> ExofsResult<usize>,
        DedupFn: FnMut(&BlobId) -> Option<DiskOffset>,
    {
        self.results.clear();

        for (idx, data) in self.pending.drain(..) {
            let blob_id = compute_blob_id(&data);
            let dedup_ref = dedup_check(&blob_id);
            let res = BlobWriter::write_blob(
                &data,
                &self.config,
                |n| alloc_fn(n),
                |off, buf| write_fn(off, buf),
                |_id| dedup_ref,
            );
            self.results
                .try_reserve(1)
                .map_err(|_| ExofsError::NoMemory)?;
            self.results.push(BatchBlobResult {
                index: idx,
                result: res,
            });
        }

        Ok(&self.results)
    }

    /// Number of pending blobs
    pub fn pending_count(&self) -> usize {
        self.pending.len()
    }

    /// Total pending bytes
    pub fn pending_bytes(&self) -> u64 {
        self.pending
            .iter()
            .fold(0u64, |acc, (_, d)| acc.saturating_add(d.len() as u64))
    }

    /// Clears the batch without writing
    pub fn clear(&mut self) {
        self.pending.clear();
    }
}

// ─────────────────────────────────────────────────────────────
// Low-level write utilities
// ─────────────────────────────────────────────────────────────

/// Writes a buffer padded to a multiple of BLOCK_SIZE (WRITE-02)
pub fn write_padded<WriteFn>(
    mut write_fn: WriteFn,
    offset: DiskOffset,
    data: &[u8],
) -> ExofsResult<usize>
where
    WriteFn: FnMut(DiskOffset, &[u8]) -> ExofsResult<usize>,
{
    let aligned = align_up(DiskOffset(data.len() as u64), BLOCK_SIZE as u64)?.0 as usize;
    if aligned == data.len() {
        // Already aligned
        let n = write_fn(offset, data)?;
        if n != data.len() {
            return Err(ExofsError::ShortWrite);
        }
        return Ok(n);
    }

    // Pad with zeros
    let mut padded = Vec::new();
    padded
        .try_reserve(aligned)
        .map_err(|_| ExofsError::NoMemory)?;
    padded.extend_from_slice(data);
    padded.resize(aligned, 0u8);

    let n = write_fn(offset, &padded)?;
    if n != padded.len() {
        return Err(ExofsError::ShortWrite);
    }
    Ok(data.len()) // returns the useful data size
}

/// Verifies a read blob header (HDR-03)
pub fn verify_blob_header(raw: &[u8]) -> ExofsResult<BlobHeaderDisk> {
    if raw.len() < BLOB_HEADER_SIZE {
        return Err(ExofsError::InvalidSize);
    }
    let hdr = BlobHeaderDisk::from_bytes(&raw[..BLOB_HEADER_SIZE])?;
    if hdr.magic != BLOB_HEADER_MAGIC {
        return Err(ExofsError::BadMagic);
    }
    if !hdr.verify_header_checksum() {
        return Err(ExofsError::ChecksumMismatch);
    }
    Ok(hdr)
}

/// Total size on disk for a blob given stored_size
pub fn blob_total_disk_size(stored_size: u32) -> u64 {
    let raw = (BLOB_HEADER_SIZE as u64).saturating_add(stored_size as u64);
    align_up(DiskOffset(raw), BLOCK_SIZE as u64)
        .map(|d| d.0)
        .unwrap_or(u64::MAX)
}

// ─────────────────────────────────────────────────────────────
// Unit tests
// ─────────────────────────────────────────────────────────────

#[cfg(test)]
use crate::fs::exofs::test_support::TestUnwrapExt;
#[cfg(test)]
mod tests {
    use super::*;

    fn make_data(n: usize, fill: u8) -> Vec<u8> {
        let v = alloc::vec![fill; n];
        v
    }

    #[test]
    fn header_size_constant() {
        assert_eq!(core::mem::size_of::<BlobHeaderDisk>(), BLOB_HEADER_SIZE);
    }

    #[test]
    fn compute_blob_id_is_raw() {
        let data = make_data(1024, 0xAB);
        let id1 = compute_blob_id(&data);
        let id2 = compute_blob_id(&data);
        assert_eq!(id1.0, id2.0);
    }

    #[test]
    fn write_blob_basic() {
        let data = make_data(512, 0x42);
        let config = BlobWriterConfig::new(EpochId(1)).no_dedup();

        let mut disk = alloc::vec![0u8; 65536];
        let alloc_fn = |_n: u64| Ok(DiskOffset(0));
        let write_fn = |off: DiskOffset, buf: &[u8]| -> ExofsResult<usize> {
            let start = off.0 as usize;
            let end = start + buf.len();
            if end <= disk.len() {
                disk[start..end].copy_from_slice(buf);
            }
            Ok(buf.len())
        };
        let dedup_fn = |_id: &BlobId| -> Option<DiskOffset> { None };

        let result = BlobWriter::write_blob(&data, &config, alloc_fn, write_fn, dedup_fn);
        assert!(result.is_ok());
        let r = result.test_unwrap();
        assert_eq!(r.original_size, 512);
        assert!(!r.dedup_hit);
    }

    #[test]
    fn verify_header_after_write() {
        let data = make_data(256, 0x77);
        let config = BlobWriterConfig::new(EpochId(5))
            .no_dedup()
            .with_algo(CompressionType::None);

        let mut disk = alloc::vec![0u8; 16384];
        let alloc_fn = |_n: u64| Ok(DiskOffset(0));
        let write_fn = |off: DiskOffset, buf: &[u8]| -> ExofsResult<usize> {
            let s = off.0 as usize;
            if s + buf.len() <= disk.len() {
                disk[s..s + buf.len()].copy_from_slice(buf);
            }
            Ok(buf.len())
        };

        let _ = BlobWriter::write_blob(&data, &config, alloc_fn, write_fn, |_| None);
        let hdr = verify_blob_header(&disk[..BLOB_HEADER_SIZE]);
        assert!(hdr.is_ok());
        let h = hdr.test_unwrap();
        assert_eq!(h.magic, BLOB_HEADER_MAGIC);
        assert_eq!(h.original_size, 256);
    }

    #[test]
    fn dedup_hit_returns_existing_offset() {
        let data = make_data(128, 0x11);
        let _id = compute_blob_id(&data);
        let config = BlobWriterConfig::new(EpochId(1));
        let existing = DiskOffset(4096);

        let alloc_fn = |_: u64| -> ExofsResult<DiskOffset> {
            panic!("alloc ne doit pas être appelé sur dédup hit")
        };
        let write_fn = |_: DiskOffset, _: &[u8]| -> ExofsResult<usize> {
            panic!("write ne doit pas être appelé sur dédup hit")
        };

        let r = BlobWriter::write_blob(&data, &config, alloc_fn, write_fn, |_bid| Some(existing))
            .test_unwrap();

        assert!(r.dedup_hit);
        assert_eq!(r.offset.0, existing.0);
    }

    #[test]
    fn short_write_detected() {
        let data = make_data(512, 0x55);
        let config = BlobWriterConfig::new(EpochId(1)).no_dedup();
        let write_fn = |_: DiskOffset, _: &[u8]| -> ExofsResult<usize> { Ok(0) };
        let r = BlobWriter::write_blob(&data, &config, |_| Ok(DiskOffset(0)), write_fn, |_| None);
        assert!(matches!(r, Err(ExofsError::ShortWrite)));
    }

    #[test]
    fn batch_writer_multiple_blobs() {
        let config = BlobWriterConfig::new(EpochId(2)).no_dedup();
        let mut bw = BatchBlobWriter::new(config);
        for i in 0..4u8 {
            bw.add(i as usize, &make_data(64, i)).test_unwrap();
        }
        assert_eq!(bw.pending_count(), 4);

        let mut off = 0u64;
        let mut disk = alloc::vec![0u8; 65536];
        let results = bw
            .flush(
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

        assert_eq!(results.len(), 4);
        for r in results {
            assert!(r.result.is_ok());
        }
    }

    #[test]
    fn disk_size_aligned_to_block() {
        let sz = BlobWriter::disk_size_for(100);
        assert_eq!(sz % BLOCK_SIZE as u64, 0);
    }

    #[test]
    fn size_to_blocks_rounds_up() {
        assert_eq!(BlobWriter::size_to_blocks(1), 1);
        assert_eq!(BlobWriter::size_to_blocks(4096), 1);
        assert_eq!(BlobWriter::size_to_blocks(4097), 2);
    }
}
