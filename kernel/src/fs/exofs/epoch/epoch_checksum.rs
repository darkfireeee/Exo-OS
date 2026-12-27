// kernel/src/fs/exofs/epoch/epoch_checksum.rs
//
// ═══════════════════════════════════════════════════════════════════════════════
// Structural checksum calculation and verification for the epoch manager
// Ring 0 · no_std · Exo-OS
// ═══════════════════════════════════════════════════════════════════════════════
//
// Centralizes blake3_hash calls for epoch structures.
// Each usage documents PRECISELY which bytes are hashed.

use crate::fs::exofs::core::{blake3_hash, ExofsError, ExofsResult};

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

// =============================================================================
// EpochRoot page checksum (layout: body_len - 32 B + 32 B checksum)
// =============================================================================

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
