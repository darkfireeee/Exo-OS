// kernel/src/fs/exofs/core/blob_id.rs
//
// ═══════════════════════════════════════════════════════════════════════════════
// BlobId — content-addressed Blake3 wrapper
// Ring 0 · no_std · Exo-OS
// ═══════════════════════════════════════════════════════════════════════════════
//
// RULE HASH-01 (CRITICAL): BlobId = Blake3(data BEFORE compression and
//   BEFORE encryption). Never computed on post-processed data.
//   Violation = 0% deduplication + inconsistent BlobIds after recovery.

use crate::fs::exofs::core::types::BlobId;

// ─────────────────────────────────────────────────────────────────────────────
// BLAKE3 — via blake3 crate (features = ["pure"])
// ─────────────────────────────────────────────────────────────────────────────
//
// RULE CRYPTO-CRATES: NEVER implement from scratch.
// Crate: blake3 v1.x, features = ["pure"] — validated 100% Rust implementation.
// Compliant with BLAKE3 v1.3.1 (https://github.com/BLAKE3-team/BLAKE3-specs).

/// Computes a 32-byte BLAKE3 hash over an arbitrary buffer.
///
/// Uses the official blake3 crate (pure Rust, no_std, no SIMD required).
/// Central hashing entry point used by all BlobIds in the filesystem.
///
/// RULE HASH-01: called on RAW data before compression/encryption.
#[inline]
pub fn blake3_hash(data: &[u8]) -> [u8; 32] {
    *blake3::hash(data).as_bytes()
}

/// The same for what may be long: `between` is called after each piece, for the others to go on.
pub fn blake3_hash_in_pieces(data: &[u8], mut between: impl FnMut()) -> [u8; 32] {
    const PIECE: usize = 64 << 10;
    let mut hasher = blake3::Hasher::new();
    for piece in data.chunks(PIECE) {
        hasher.update(piece);
        between();
    }
    *hasher.finalize().as_bytes()
}

// ─────────────────────────────────────────────────────────────────────────────
// Additional methods on BlobId
// ─────────────────────────────────────────────────────────────────────────────

impl BlobId {
    /// Creates a BlobId by hashing raw data with Blake3.
    ///
    /// RULE HASH-01: call on RAW data, before compression/encryption.
    #[inline]
    pub fn from_bytes_blake3(raw_data: &[u8]) -> Self {
        Self(blake3_hash(raw_data))
    }

    /// Creates a BlobId from a raw 32-byte array (on-disk deserialization).
    ///
    /// No validation — use `verify_blob_id` to verify integrity.
    #[cfg(test)]
    #[inline]
    pub fn from_raw(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// CRC32C Castagnoli module — integrity utility
// ─────────────────────────────────────────────────────────────────────────────

/// CRC32C module for on-disk integrity checks.
pub mod crc32c {
    /// CRC32C Castagnoli polynomial.
    const CASTAGNOLI_POLY: u32 = 0x82F63B78;

    /// `TABLES[k][b]`: effect of the byte `b` followed by `k` zero bytes.
    static TABLES: [[u32; 256]; 8] = tables();

    const fn tables() -> [[u32; 256]; 8] {
        let mut tables = [[0u32; 256]; 8];
        let mut byte = 0;
        while byte < 256 {
            let mut crc = byte as u32;
            let mut bit = 0;
            while bit < 8 {
                crc = (crc >> 1) ^ (CASTAGNOLI_POLY & (crc & 1).wrapping_neg());
                bit += 1;
            }
            tables[0][byte] = crc;
            byte += 1;
        }
        let mut k = 1;
        while k < 8 {
            let mut byte = 0;
            while byte < 256 {
                let before = tables[k - 1][byte];
                tables[k][byte] = (before >> 8) ^ tables[0][(before & 0xFF) as usize];
                byte += 1;
            }
            k += 1;
        }
        tables
    }

    /// Updates a CRC32C with a data buffer.
    ///
    /// Usage: `let crc = crc32c_update(0, data);`
    pub fn crc32c_update(mut crc: u32, data: &[u8]) -> u32 {
        crc = !crc;
        // Eight bytes at a time: this runs on every byte of every file read from the disk.
        let mut words = data.chunks_exact(8);
        for word in &mut words {
            let [a, b, c, d, e, f, g, h] = [0, 1, 2, 3, 4, 5, 6, 7].map(|i| usize::from(word[i]));
            let [w, x, y, z] = crc.to_le_bytes().map(usize::from);
            crc = TABLES[7][a ^ w] ^ TABLES[6][b ^ x] ^ TABLES[5][c ^ y] ^ TABLES[4][d ^ z]
                ^ TABLES[3][e] ^ TABLES[2][f] ^ TABLES[1][g] ^ TABLES[0][h];
        }
        for &byte in words.remainder() {
            crc = (crc >> 8) ^ TABLES[0][((crc ^ u32::from(byte)) & 0xFF) as usize];
        }
        !crc
    }

    /// Computes the CRC32C of a buffer from zero.
    #[cfg(test)]
    #[inline]
    pub fn crc32c(data: &[u8]) -> u32 {
        crc32c_update(0, data)
    }

    #[test]
    fn a_hash_in_pieces_is_the_same() {
        let data: alloc::vec::Vec<u8> = (0..200_000u32).map(|i| (i * 7 + (i >> 9)) as u8).collect();
        for size in [0, 1, 65_535, 65_536, 65_537, 131_072, 200_000] {
            let mut pieces = 0;
            assert_eq!(super::blake3_hash_in_pieces(&data[..size], || pieces += 1), super::blake3_hash(&data[..size]), "{size}");
            assert_eq!(pieces, size.div_ceil(65_536));
        }
    }

    #[test]
    fn eight_bytes_at_a_time_give_the_same_result() {
        let bit_by_bit = |data: &[u8]| {
            !data.iter().fold(u32::MAX, |crc, &byte| {
                (0..8).fold(crc ^ u32::from(byte), |crc, _| (crc >> 1) ^ (CASTAGNOLI_POLY & (crc & 1).wrapping_neg()))
            })
        };
        assert_eq!(crc32c(b"123456789"), 0xE306_9283);
        let data: [u8; 100] = core::array::from_fn(|i| (i * i + 7) as u8);
        for end in 0..data.len() {
            assert_eq!(crc32c(&data[..end]), bit_by_bit(&data[..end]));
            // In two steps, as for a file read block after block.
            assert_eq!(crc32c_update(crc32c(&data[..end / 3]), &data[end / 3..end]), bit_by_bit(&data[..end]));
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// BlobIdSet — fixed-capacity BlobId set
// ─────────────────────────────────────────────────────────────────────────────

// BlobId = [u8; 32] defined in module imports (crate::fs::exofs::core::types::BlobId)
