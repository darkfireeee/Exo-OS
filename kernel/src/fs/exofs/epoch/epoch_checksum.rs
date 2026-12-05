// kernel/src/fs/exofs/epoch/epoch_checksum.rs
//
// ═══════════════════════════════════════════════════════════════════════════════
// Structural checksum calculation and verification for the epoch manager
// Ring 0 · no_std · Exo-OS
// ═══════════════════════════════════════════════════════════════════════════════
//
// Centralizes blake3_hash calls for epoch structures.
// Each usage documents PRECISELY which bytes are hashed.

use crate::fs::exofs::core::{blake3_hash, ExofsError, ExofsResult, EPOCH_ROOT_MAGIC, EXOFS_MAGIC};
use crate::fs::exofs::epoch::epoch_record::EpochRecord;

// =============================================================================
// EpochRecord checksum (104 bytes, body = 72 B, checksum = 32 B)
// =============================================================================

/// Computes the Blake3 checksum of an EpochRecord's body.
///
/// The body consists of the first 72 bytes of the record.
/// The last 32 bytes are reserved for storing the checksum computed here.
///
/// # EpochRecord Layout (104 bytes)
/// ```text
/// [0..4]   magic          u32
/// [4..6]   version        u16
/// [6..8]   flags          u16
/// [8..16]  epoch_id       u64
/// [16..24] timestamp      u64
/// [24..56] root_oid       [u8;32]
/// [56..64] root_offset    u64
/// [64..72] prev_slot      u64
/// [72..76] object_count   u32     ← in the body (72 bytes)
/// [76..80] _pad           [u8;4]  ← in the body
/// [80..104] checksum      [u8;32] ← NOT included in the hash (self-referential)
/// WARNING: body = [0..72] only (not the 4 object_count/pad bytes
///          at offsets 72-80). See spec section 2.4.
/// ```
pub const EPOCH_RECORD_BODY_LEN: usize = 72;

/// EpochRecord body used for checksum computation.
///
/// Returns the first 72 bytes as an array.
fn epoch_record_body(record: &EpochRecord) -> [u8; EPOCH_RECORD_BODY_LEN] {
    let mut body = [0u8; EPOCH_RECORD_BODY_LEN];
    // SAFETY: EpochRecord is #[repr(C, packed)], Copy, size 104 bytes.
    // Copying the first 72 bytes reads magic..prev_slot.
    // SAFETY: safety invariant verified by the caller's preconditions.
    unsafe {
        core::ptr::copy_nonoverlapping(
            record as *const EpochRecord as *const u8,
            body.as_mut_ptr(),
            EPOCH_RECORD_BODY_LEN,
        );
    }
    body
}

/// Computes the Blake3 checksum of an EpochRecord.
///
/// Only the first `EPOCH_RECORD_BODY_LEN` (72) bytes are hashed.
pub fn compute_epoch_record_checksum(record: &EpochRecord) -> [u8; 32] {
    let body = epoch_record_body(record);
    blake3_hash(&body)
}

/// Verifies the Blake3 checksum of an EpochRecord (constant-time).
///
/// # Rules
/// - `V-13 / SEC-08`: constant-time comparison (XOR fold).
/// - `HDR-03`: called AFTER verifying the magic.
///
/// # Returns
/// - `Ok(())` if the checksum is valid.
/// - `Err(ChecksumMismatch)` if tampered/corrupted.
pub fn verify_epoch_record_checksum(record: &EpochRecord) -> ExofsResult<()> {
    let expected = compute_epoch_record_checksum(record);
    // Read stored checksum (bytes 72..104 of the record).
    let ptr = record as *const EpochRecord as *const u8;
    // SAFETY: safety invariant verified by the caller's preconditions.
    let stored: [u8; 32] = unsafe {
        let mut arr = [0u8; 32];
        core::ptr::copy_nonoverlapping(ptr.add(EPOCH_RECORD_BODY_LEN), arr.as_mut_ptr(), 32);
        arr
    };
    if !ct_eq_32(&expected, &stored) {
        return Err(ExofsError::ChecksumMismatch);
    }
    Ok(())
}

// =============================================================================
// EpochRoot page checksum (layout: body_len - 32 B + 32 B checksum)
// =============================================================================

/// Computes the Blake3 checksum of an EpochRoot page body.
///
/// The page has the format: [body: page.len()-32 bytes][checksum: 32 bytes].
/// The checksum covers ALL bytes of the body, including the `next_page` header
/// field (RULE CHAIN-01: next_page included in checksum).
///
/// # Errors
/// - `CorruptedStructure` if the page is too short (<= 32 bytes).
pub fn compute_epoch_root_page_checksum(page_data: &[u8]) -> ExofsResult<[u8; 32]> {
    let body_len = page_data
        .len()
        .checked_sub(32)
        .ok_or(ExofsError::CorruptedStructure)?;
    if body_len == 0 {
        return Err(ExofsError::CorruptedStructure);
    }
    Ok(blake3_hash(&page_data[..body_len]))
}

/// Seals an EpochRoot page by writing the Blake3 checksum into the last 32 bytes.
///
/// Must be called after all entries have been written into the page,
/// and AFTER setting the `next_page` field (RULE CHAIN-01).
///
/// # Errors
/// - `CorruptedStructure` if `page_data.len() <= 32`.
pub fn seal_epoch_root_page(page_data: &mut [u8]) -> ExofsResult<()> {
    let body_len = page_data
        .len()
        .checked_sub(32)
        .ok_or(ExofsError::CorruptedStructure)?;
    if body_len == 0 {
        return Err(ExofsError::CorruptedStructure);
    }
    let checksum = blake3_hash(&page_data[..body_len]);
    page_data[body_len..].copy_from_slice(&checksum);
    Ok(())
}

/// Verifies the checksum of an EpochRoot page read from disk.
///
/// Returns `Ok(())` if valid, `Err(ChecksumMismatch)` otherwise.
pub fn verify_epoch_root_page_checksum(page_data: &[u8]) -> ExofsResult<()> {
    let body_len = page_data
        .len()
        .checked_sub(32)
        .ok_or(ExofsError::CorruptedStructure)?;
    let expected = blake3_hash(&page_data[..body_len]);
    let stored: [u8; 32] = {
        let slice = &page_data[body_len..];
        if slice.len() != 32 {
            return Err(ExofsError::CorruptedStructure);
        }
        let mut arr = [0u8; 32];
        arr.copy_from_slice(slice);
        arr
    };
    if !ct_eq_32(&expected, &stored) {
        return Err(ExofsError::ChecksumMismatch);
    }
    Ok(())
}

// =============================================================================
// Combined magic + checksum verification (generic)
// =============================================================================

/// Verifies magic then checksum of an arbitrary page.
///
/// Verification order (RULE V-13 / CHAIN-01):
/// 1. Magic FIRST (4 LE bytes at offset 0).
/// 2. Blake3 checksum if magic is valid.
///
/// # Parameters
/// - `page_data`      : raw page contents (body + trailing 32 B checksum).
/// - `magic_expected` : expected value at bytes 0..4 (little-endian).
///
/// # Errors
/// - `CorruptedStructure` : page too short.
/// - `InvalidMagic`       : incorrect magic.
/// - `ChecksumMismatch`   : corrupted contents.
pub fn verify_page_integrity(page_data: &[u8], magic_expected: u32) -> ExofsResult<()> {
    if page_data.len() < 36 {
        return Err(ExofsError::CorruptedStructure);
    }
    // RULE V-13: magic FIRST.
    let magic = u32::from_le_bytes([page_data[0], page_data[1], page_data[2], page_data[3]]);
    if magic != magic_expected {
        return Err(ExofsError::InvalidMagic);
    }
    // Checksum over the body (everything except the last 32 bytes).
    verify_epoch_root_page_checksum(page_data)
}

/// Variant for EpochRootPages (magic = EPOCH_ROOT_MAGIC).
#[inline]
pub fn verify_epoch_root_page_integrity(page_data: &[u8]) -> ExofsResult<()> {
    verify_page_integrity(page_data, EPOCH_ROOT_MAGIC)
}

/// Variant for superblock pages (magic = EXOFS_MAGIC).
#[inline]
pub fn verify_superblock_page_integrity(page_data: &[u8]) -> ExofsResult<()> {
    verify_page_integrity(page_data, EXOFS_MAGIC)
}

// =============================================================================
// Incremental checksum (simplified Blake3 accumulator)
// =============================================================================

/// Incremental checksum context for variable-size structures.
///
/// Computes a Blake3 hash across multiple non-contiguous slices
/// without intermediate copying.
///
/// Implementation: accumulates into a 4 KB buffer, then final hash.
/// For structures > 4 KB, hashes are chained (hash of hashes).
pub struct IncrementalChecksum {
    /// Accumulation buffer.
    buf: [u8; 4096],
    /// Number of bytes accumulated in `buf`.
    buf_pos: usize,
    /// Intermediate hash if the buffer has already been flushed.
    intermediate: Option<[u8; 32]>,
    /// Total bytes processed.
    total_bytes: u64,
}

impl IncrementalChecksum {
    /// Creates a new incremental checksum context.
    pub fn new() -> Self {
        IncrementalChecksum {
            buf: [0u8; 4096],
            buf_pos: 0,
            intermediate: None,
            total_bytes: 0,
        }
    }

    /// Appends data to the context.
    pub fn update(&mut self, data: &[u8]) {
        let mut remaining = data;
        while !remaining.is_empty() {
            let space = 4096 - self.buf_pos;
            let to_copy = remaining.len().min(space);
            self.buf[self.buf_pos..self.buf_pos + to_copy].copy_from_slice(&remaining[..to_copy]);
            self.buf_pos += to_copy;
            self.total_bytes = self.total_bytes.saturating_add(to_copy as u64);
            remaining = &remaining[to_copy..];

            if self.buf_pos == 4096 {
                self.flush_buffer();
            }
        }
    }

    /// Appends a LE u32 to the context.
    pub fn update_u32(&mut self, val: u32) {
        self.update(&val.to_le_bytes());
    }

    /// Appends a LE u64 to the context.
    pub fn update_u64(&mut self, val: u64) {
        self.update(&val.to_le_bytes());
    }

    /// Finalizes the computation and returns the 32-byte Blake3 hash.
    pub fn finalize(self) -> [u8; 32] {
        match self.intermediate {
            None => {
                // Everything fits in the buffer.
                blake3_hash(&self.buf[..self.buf_pos])
            }
            Some(prev_hash) => {
                // Chaining: hash(prev_hash || buf_tail).
                let mut combined = [0u8; 32 + 4096];
                combined[..32].copy_from_slice(&prev_hash);
                combined[32..32 + self.buf_pos].copy_from_slice(&self.buf[..self.buf_pos]);
                blake3_hash(&combined[..32 + self.buf_pos])
            }
        }
    }

    /// Flushes the internal buffer and updates the intermediate hash.
    fn flush_buffer(&mut self) {
        let hash = blake3_hash(&self.buf[..self.buf_pos]);
        self.intermediate = Some(match self.intermediate {
            None => hash,
            Some(prev) => {
                let mut combined = [0u8; 64];
                combined[..32].copy_from_slice(&prev);
                combined[32..].copy_from_slice(&hash);
                blake3_hash(&combined)
            }
        });
        self.buf_pos = 0;
    }
}

// =============================================================================
// Constant-time comparison utilities
// =============================================================================

/// Constant-time comparison of two 32-byte arrays.
///
/// RULE SEC-08: never short-circuit on checksums.
/// Returns `true` if the arrays are identical.
#[inline]
pub fn ct_eq_32(a: &[u8; 32], b: &[u8; 32]) -> bool {
    let mut acc: u8 = 0;
    for i in 0..32 {
        acc |= a[i] ^ b[i];
    }
    acc == 0
}

/// Constant-time comparison of two arbitrary slices.
///
/// Returns `false` immediately if lengths differ (OK because length is
/// not secret).
#[inline]
pub fn ct_eq_slice(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut acc: u8 = 0;
    for i in 0..a.len() {
        acc |= a[i] ^ b[i];
    }
    acc == 0
}

// =============================================================================
// Checksum of an arbitrary object (for on-disk structures)
// =============================================================================

/// Computes the Blake3 checksum of an on-disk object's raw contents.
///
/// `data`: slice of the object's bytes BEFORE the checksum field.
/// Returns the 32-byte hash to write into the object's checksum field.
#[inline]
pub fn compute_struct_checksum(data: &[u8]) -> [u8; 32] {
    blake3_hash(data)
}

/// Verifies the checksum of a generic-format on-disk structure.
///
/// `data`: slice containing the body + the trailing 32 checksum bytes.
/// `body_len`: number of body bytes (must equal `data.len() - 32`).
pub fn verify_struct_checksum(data: &[u8], body_len: usize) -> ExofsResult<()> {
    if data.len() != body_len.saturating_add(32) {
        return Err(ExofsError::CorruptedStructure);
    }
    let expected = blake3_hash(&data[..body_len]);
    let stored: [u8; 32] = {
        let mut arr = [0u8; 32];
        arr.copy_from_slice(&data[body_len..]);
        arr
    };
    if !ct_eq_32(&expected, &stored) {
        return Err(ExofsError::ChecksumMismatch);
    }
    Ok(())
}
