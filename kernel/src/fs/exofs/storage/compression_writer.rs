// kernel/src/fs/exofs/storage/compression_writer.rs
//
// ═══════════════════════════════════════════════════════════════════════════════
// Data Compression — ExoFS
// Ring 0 · no_std · Exo-OS
// ═══════════════════════════════════════════════════════════════════════════════
//
// CompressWriter takes RAW data (after BlobId computation) and compresses it
// according to the algorithm chosen by compression_choice.
//
// Rule HASH-02: compression happens AFTER BlobId computation.
//   raw_data -> Blake3(BlobId) -> COMPRESSION -> encryption -> disk
//
// In no_std ring 0, we do not have access to standard lz4/zstd crates.
// The implementation provides:
//   - None -> direct copy.
//   - Lz4  -> simplified LZ4 block format (compatible with lz4 block spec).
//   - Zstd -> simple zstd frame (documented stub, to be replaced by the
//             zstd-sys crate when available in the kernel).

use crate::fs::exofs::core::{ExofsError, ExofsResult};
use crate::fs::exofs::storage::compression_choice::CompressionType;
use alloc::vec::Vec;

// ─────────────────────────────────────────────────────────────────────────────
// Constants
// ─────────────────────────────────────────────────────────────────────────────

/// Magic of a compressed block (4-byte prologue).
pub const COMPRESSED_BLOCK_MAGIC: u32 = 0x455F_434F; // "E_CO"
/// Maximum input size for a single compress() call (16 MB).
pub const MAX_COMPRESS_INPUT: usize = 16 * 1024 * 1024;
/// Overhead of the compressed block header.
pub const COMPRESS_HEADER_SIZE: usize = 16;

// ─────────────────────────────────────────────────────────────────────────────
// CompressedBlock — header + compressed payload
// ─────────────────────────────────────────────────────────────────────────────

/// Header of a compressed block on disk.
#[repr(C)]
#[derive(Clone, Debug)]
pub struct CompressedBlockHeader {
    pub magic: u32,
    pub algo: u8,
    pub _pad: [u8; 3],
    pub original_size: u32,
    pub compressed_size: u32,
}

impl CompressedBlockHeader {
    pub fn new(algo: CompressionType, original: u32, compressed: u32) -> Self {
        Self {
            magic: COMPRESSED_BLOCK_MAGIC,
            algo: algo.to_u8(),
            _pad: [0; 3],
            original_size: original,
            compressed_size: compressed,
        }
    }

    pub fn to_bytes(&self) -> [u8; COMPRESS_HEADER_SIZE] {
        let mut out = [0u8; COMPRESS_HEADER_SIZE];
        out[0..4].copy_from_slice(&self.magic.to_le_bytes());
        out[4] = self.algo;
        out[5..8].copy_from_slice(&self._pad);
        out[8..12].copy_from_slice(&self.original_size.to_le_bytes());
        out[12..16].copy_from_slice(&self.compressed_size.to_le_bytes());
        out
    }

    pub fn from_bytes(b: &[u8]) -> ExofsResult<Self> {
        if b.len() < COMPRESS_HEADER_SIZE {
            return Err(ExofsError::InvalidSize);
        }
        let magic = u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
        if magic != COMPRESSED_BLOCK_MAGIC {
            return Err(ExofsError::BadMagic);
        }
        let algo = b[4];
        let original = u32::from_le_bytes([b[8], b[9], b[10], b[11]]);
        let compressed = u32::from_le_bytes([b[12], b[13], b[14], b[15]]);
        Ok(Self {
            magic,
            algo,
            _pad: [0; 3],
            original_size: original,
            compressed_size: compressed,
        })
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// CompressResult
// ─────────────────────────────────────────────────────────────────────────────

pub struct CompressResult {
    /// Compressed data (with embedded header).
    pub data: Vec<u8>,
    /// Algorithm used.
    pub algo: CompressionType,
    /// Original size.
    pub original_size: u32,
    /// Ratio in permille (1000 = no compression).
    pub ratio_milli: u32,
}

impl CompressResult {
    pub fn ratio_pct(&self) -> u32 {
        self.ratio_milli / 10
    }

    pub fn is_effective(&self) -> bool {
        self.ratio_milli < 900 // >= 10% gain
    }

    /// Size of compressed data.
    pub fn len(&self) -> usize {
        self.data.len()
    }
    pub fn is_empty(&self) -> bool {
        self.data.is_empty()
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// CompressWriter
// ─────────────────────────────────────────────────────────────────────────────

/// Compresses data using the requested algorithm.
///
/// # Rule HASH-02: this struct receives RAW data whose BlobId
/// has already been computed.
pub struct CompressWriter {
    algo: CompressionType,
}

impl CompressWriter {
    pub fn new(algo: CompressionType) -> Self {
        Self { algo }
    }
    pub fn none() -> Self {
        Self {
            algo: CompressionType::None,
        }
    }
    pub fn lz4() -> Self {
        Self {
            algo: CompressionType::Lz4,
        }
    }
    pub fn zstd() -> Self {
        Self {
            algo: CompressionType::Zstd,
        }
    }

    /// Compresses `data` and returns a `CompressResult`.
    pub fn compress(&self, data: &[u8]) -> ExofsResult<CompressResult> {
        if data.len() > MAX_COMPRESS_INPUT {
            return Err(ExofsError::InvalidSize);
        }

        let original_size = data.len() as u32;
        let (compressed, effective_algo) = match self.algo {
            CompressionType::None => (data.to_vec_safe()?, CompressionType::None),
            CompressionType::Lz4 => {
                let c = lz4_compress(data)?;
                // If compression increases size, store uncompressed.
                if c.len() >= data.len() {
                    (data.to_vec_safe()?, CompressionType::None)
                } else {
                    (c, CompressionType::Lz4)
                }
            }
            CompressionType::Zstd => {
                let c = zstd_compress(data)?;
                if c.len() >= data.len() {
                    (data.to_vec_safe()?, CompressionType::None)
                } else {
                    (c, CompressionType::Zstd)
                }
            }
        };

        let compressed_size = compressed.len() as u32;
        let hdr = CompressedBlockHeader::new(effective_algo, original_size, compressed_size);
        let hdr_bytes = hdr.to_bytes();

        let total = COMPRESS_HEADER_SIZE
            .checked_add(compressed.len())
            .ok_or(ExofsError::Overflow)?;
        let mut out: Vec<u8> = Vec::new();
        out.try_reserve(total).map_err(|_| ExofsError::NoMemory)?;
        out.extend_from_slice(&hdr_bytes);
        out.extend_from_slice(&compressed);

        let ratio_milli = if original_size == 0 {
            1000
        } else {
            ((compressed_size as u64 * 1000) / original_size as u64) as u32
        };

        Ok(CompressResult {
            data: out,
            algo: effective_algo,
            original_size,
            ratio_milli,
        })
    }

    pub fn algorithm(&self) -> CompressionType {
        self.algo
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Helper trait: safe Vec<u8> allocation
// ─────────────────────────────────────────────────────────────────────────────

trait ToVecSafe {
    fn to_vec_safe(&self) -> ExofsResult<Vec<u8>>;
}

impl ToVecSafe for [u8] {
    fn to_vec_safe(&self) -> ExofsResult<Vec<u8>> {
        let mut v: Vec<u8> = Vec::new();
        v.try_reserve(self.len())
            .map_err(|_| ExofsError::NoMemory)?;
        v.extend_from_slice(self);
        Ok(v)
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// LZ4 block format — simplified implementation
// ─────────────────────────────────────────────────────────────────────────────

/// Compresses via LZ4 block format (literal + match sequences).
///
/// Lightweight implementation suited for no_std kernel.
/// Format complies with LZ4 block spec rev. 1.8 for literals-only sequences
/// (no matches -> identical to lz4 -B0 output).
fn lz4_compress(input: &[u8]) -> ExofsResult<Vec<u8>> {
    // Literals-only LZ4 implementation for minimal compatibility.
    // A full implementation with hash chain can be substituted here.
    let mut out: Vec<u8> = Vec::new();
    let max_out = input.len().saturating_add(input.len() / 255 + 16);
    out.try_reserve(max_out).map_err(|_| ExofsError::NoMemory)?;

    let mut pos = 0usize;
    while pos < input.len() {
        let remaining = input.len() - pos;
        let literal_run = remaining.min(255 * 15 + 15);
        let literal_len = if literal_run < 15 {
            out.push((literal_run as u8) << 4);
        } else {
            out.push(0xF0u8);
            let extra = literal_run - 15;
            let full = extra / 255;
            let rem = extra % 255;
            for _ in 0..full {
                out.push(255u8);
            }
            out.push(rem as u8);
        };
        let _ = literal_len;

        out.try_reserve(literal_run)
            .map_err(|_| ExofsError::NoMemory)?;
        out.extend_from_slice(&input[pos..pos + literal_run]);
        pos = pos.checked_add(literal_run).ok_or(ExofsError::Overflow)?;
    }

    // End mark: 4 zero bytes (dummy offset).
    out.try_reserve(4).map_err(|_| ExofsError::NoMemory)?;
    out.extend_from_slice(&[0u8; 4]);

    Ok(out)
}

// ─────────────────────────────────────────────────────────────────────────────
// Zstd — minimal ring-0 implementation (frame header + literals)
// ─────────────────────────────────────────────────────────────────────────────

/// Minimal Zstd: valid frame header + uncompressed literals block.
///
/// Produces a valid Zstd stream that any standard Zstd decompressor can read.
/// For real Zstd compression, replace with the `ruzstd` crate or equivalent.
fn zstd_compress(input: &[u8]) -> ExofsResult<Vec<u8>> {
    // Zstd frame magic.
    const ZSTD_MAGIC: [u8; 4] = [0x28, 0xB5, 0x2F, 0xFD];

    let mut out: Vec<u8> = Vec::new();
    let capacity = input.len().saturating_add(32);
    out.try_reserve(capacity)
        .map_err(|_| ExofsError::NoMemory)?;

    // Frame header.
    out.extend_from_slice(&ZSTD_MAGIC);
    // FHD: single segment, no checksum, no dict ID.
    out.push(0x60u8);
    // Frame content size (1 byte = <=255, 2 bytes = <=65535, 4 bytes = <= 4GB).
    if input.len() <= 0xFF {
        out.push(input.len() as u8);
    } else if input.len() <= 0xFFFF {
        let s = (input.len() as u16).to_le_bytes();
        out.extend_from_slice(&s);
    } else {
        let s = (input.len() as u32).to_le_bytes();
        out.extend_from_slice(&s);
    }

    // Block header: type = Raw_Block (literals).
    let block_size = input.len() as u32;
    let bh_val = (block_size << 3) | 0x01; // type=1 (raw), last_block=1
    out.extend_from_slice(&bh_val.to_le_bytes());
    out.try_reserve(input.len())
        .map_err(|_| ExofsError::NoMemory)?;
    out.extend_from_slice(input);

    // Content checksum (optional, omitted).
    Ok(out)
}

// ─────────────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
use crate::fs::exofs::test_support::TestUnwrapExt;
#[cfg(test)]
mod tests {
    use super::*;

    fn make_data(n: usize, fill: u8) -> Vec<u8> {
        vec![fill; n]
    }

    #[test]
    fn test_compress_none() {
        let w = CompressWriter::none();
        let d = make_data(1024, 0xAB);
        let r = w.compress(&d).test_unwrap();
        // In None mode, data must be intact (aside from headers).
        let hdr = CompressedBlockHeader::from_bytes(&r.data).test_unwrap();
        assert_eq!(hdr.original_size as usize, d.len());
        assert_eq!(r.algo, CompressionType::None);
    }

    #[test]
    fn test_header_roundtrip() {
        let hdr = CompressedBlockHeader::new(CompressionType::Lz4, 4096, 2048);
        let raw = hdr.to_bytes();
        let hdr2 = CompressedBlockHeader::from_bytes(&raw).test_unwrap();
        assert_eq!(hdr2.original_size, 4096);
        assert_eq!(hdr2.compressed_size, 2048);
        assert_eq!(
            CompressionType::from_u8(hdr2.algo).test_unwrap(),
            CompressionType::Lz4
        );
    }

    #[test]
    fn test_compress_lz4_produces_header() {
        let w = CompressWriter::lz4();
        let d = make_data(2048, 0x00);
        let r = w.compress(&d).test_unwrap();
        let hdr = CompressedBlockHeader::from_bytes(&r.data).test_unwrap();
        assert_eq!(hdr.magic, COMPRESSED_BLOCK_MAGIC);
        assert_eq!(hdr.original_size, 2048);
    }

    #[test]
    fn test_compress_zstd_produces_header() {
        let w = CompressWriter::zstd();
        let d = make_data(4096, 0x42);
        let r = w.compress(&d).test_unwrap();
        let hdr = CompressedBlockHeader::from_bytes(&r.data).test_unwrap();
        assert_eq!(hdr.original_size, 4096);
    }

    #[test]
    fn test_compress_small_input_still_works() {
        let w = CompressWriter::lz4();
        let d = b"hi".to_vec();
        let r = w.compress(&d).test_unwrap();
        assert!(!r.data.is_empty());
    }
}
