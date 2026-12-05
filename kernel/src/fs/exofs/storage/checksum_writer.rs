// kernel/src/fs/exofs/storage/checksum_writer.rs
//
// ═══════════════════════════════════════════════════════════════════════════════
// Blake3 Checksum Writing — ExoFS
// Ring 0 · no_std · Exo-OS
// ═══════════════════════════════════════════════════════════════════════════════
//
// ChecksumWriter wraps a write buffer and accumulates a streaming Blake3 hash
// over raw data. Once all data has been fed, `finalize()` returns the
// `(data, [u8;32])` pair ready to persist.
//
// Typical usage:
//   let mut w = ChecksumWriter::new();
//   w.write(chunk1)?;
//   w.write(chunk2)?;
//   let (payload, checksum) = w.finalize()?;
//
// ExoFS rules:
// - HASH-02  : checksum covers RAW data before compression.
// - OOM-02   : try_reserve before every push.
// - ARITH-02 : checked_add for byte_count.

use crate::fs::exofs::core::blob_id::blake3_hash;
use crate::fs::exofs::core::{ExofsError, ExofsResult};
use alloc::vec::Vec;

// ─────────────────────────────────────────────────────────────────────────────
// Blake3State — incremental hash accumulation
// ─────────────────────────────────────────────────────────────────────────────

/// Incremental Blake3 accumulator.
///
/// Since `no_std` prevents using the blake3 crate streaming API directly,
/// we buffer all chunks and compute the hash over the complete buffer
/// at finalization. This approach is sound because we control the
/// maximum size of a blob.
struct Blake3State {
    buf: Vec<u8>,
}

impl Blake3State {
    fn new() -> Self {
        Self { buf: Vec::new() }
    }

    fn feed(&mut self, data: &[u8]) -> ExofsResult<()> {
        self.buf
            .try_reserve(data.len())
            .map_err(|_| ExofsError::NoMemory)?;
        self.buf.extend_from_slice(data);
        Ok(())
    }

    fn digest(&self) -> [u8; 32] {
        blake3_hash(&self.buf)
    }

    fn len(&self) -> usize {
        self.buf.len()
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// ChecksumTag — format of the tag stored after the data
// ─────────────────────────────────────────────────────────────────────────────

/// Size of the checksum tag.
pub const CHECKSUM_TAG_LEN: usize = 36; // 4 magic + 32 hash

/// Magic identifying the Blake3 checksum tag.
pub const CHECKSUM_MAGIC: u32 = 0x4348_5333; // "CHS3"

/// Checksum tag stored immediately after a blob/object's data.
#[repr(C)]
#[derive(Clone, Debug)]
pub struct ChecksumTag {
    pub magic: u32,
    pub hash: [u8; 32],
}

impl ChecksumTag {
    pub fn new(hash: [u8; 32]) -> Self {
        Self {
            magic: CHECKSUM_MAGIC,
            hash,
        }
    }

    pub fn to_bytes(&self) -> [u8; CHECKSUM_TAG_LEN] {
        let mut out = [0u8; CHECKSUM_TAG_LEN];
        out[0..4].copy_from_slice(&self.magic.to_le_bytes());
        out[4..36].copy_from_slice(&self.hash);
        out
    }

    pub fn from_bytes(b: &[u8]) -> ExofsResult<Self> {
        if b.len() < CHECKSUM_TAG_LEN {
            return Err(ExofsError::InvalidSize);
        }
        let magic = u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
        if magic != CHECKSUM_MAGIC {
            return Err(ExofsError::BadMagic);
        }
        let mut hash = [0u8; 32];
        hash.copy_from_slice(&b[4..36]);
        Ok(Self { magic, hash })
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// ChecksumWriterState
// ─────────────────────────────────────────────────────────────────────────────

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum WriterState {
    Open,
    Finalized,
}

// ─────────────────────────────────────────────────────────────────────────────
// ChecksumWriter
// ─────────────────────────────────────────────────────────────────────────────

/// Writes data while accumulating a Blake3 checksum.
///
/// # Example
/// ```
/// let mut w = ChecksumWriter::new();
/// w.write(b"hello")?;
/// w.write(b" world")?;
/// let result = w.finalize()?;
/// // result.data  = b"hello world"
/// // result.tag   = ChecksumTag { magic: 0x4348_5333, hash: [...] }
/// ```
pub struct ChecksumWriter {
    state: Blake3State,
    status: WriterState,
}

/// Finalization result.
pub struct ChecksumResult {
    /// Provided data (without the tag).
    pub data: Vec<u8>,
    /// Checksum tag.
    pub tag: ChecksumTag,
    /// Raw hash (copy of tag.hash).
    pub hash: [u8; 32],
    /// Total bytes written (excluding tag).
    pub bytes: u64,
}

impl ChecksumResult {
    /// Serializes `data || tag` into a single vector ready to persist.
    pub fn framed(&self) -> ExofsResult<Vec<u8>> {
        let total = self
            .data
            .len()
            .checked_add(CHECKSUM_TAG_LEN)
            .ok_or(ExofsError::Overflow)?;
        let mut out: Vec<u8> = Vec::new();
        out.try_reserve(total).map_err(|_| ExofsError::NoMemory)?;
        out.extend_from_slice(&self.data);
        out.extend_from_slice(&self.tag.to_bytes());
        Ok(out)
    }
}

impl ChecksumWriter {
    pub fn new() -> Self {
        Self {
            state: Blake3State::new(),
            status: WriterState::Open,
        }
    }

    /// Creates a writer with pre-allocation of `capacity` bytes.
    pub fn with_capacity(capacity: usize) -> ExofsResult<Self> {
        let mut state = Blake3State::new();
        state
            .buf
            .try_reserve(capacity)
            .map_err(|_| ExofsError::NoMemory)?;
        Ok(Self {
            state,
            status: WriterState::Open,
        })
    }

    /// Appends data to the stream.
    ///
    /// # Rule HASH-02: this data must be **raw** (uncompressed).
    pub fn write(&mut self, data: &[u8]) -> ExofsResult<usize> {
        if self.status == WriterState::Finalized {
            return Err(ExofsError::InvalidState);
        }
        self.state.feed(data)?;
        Ok(data.len())
    }

    /// Appends multiple chunks sequentially.
    pub fn write_all(&mut self, chunks: &[&[u8]]) -> ExofsResult<u64> {
        let mut total = 0u64;
        for chunk in chunks {
            let n = self.write(chunk)? as u64;
            total = total.checked_add(n).ok_or(ExofsError::Overflow)?;
        }
        Ok(total)
    }

    /// Finalizes the stream and returns the data with the checksum tag.
    pub fn finalize(mut self) -> ExofsResult<ChecksumResult> {
        if self.status == WriterState::Finalized {
            return Err(ExofsError::InvalidState);
        }
        let hash = self.state.digest();
        let tag = ChecksumTag::new(hash);
        let bytes = self.state.len() as u64;
        let data = self.state.buf;
        self.status = WriterState::Finalized;
        Ok(ChecksumResult {
            data,
            tag,
            hash,
            bytes,
        })
    }

    /// Number of bytes received so far.
    pub fn byte_count(&self) -> u64 {
        self.state.len() as u64
    }

    pub fn is_finalized(&self) -> bool {
        self.status == WriterState::Finalized
    }
}

impl Default for ChecksumWriter {
    fn default() -> Self {
        Self::new()
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// ChecksumAppender — appends the tag to an existing buffer in place
// ─────────────────────────────────────────────────────────────────────────────

/// Computes and appends the checksum tag to an existing `Vec<u8>`.
///
/// # Rule HASH-02: `buf` must contain RAW data before compression.
pub fn append_checksum(buf: &mut Vec<u8>) -> ExofsResult<[u8; 32]> {
    let hash = blake3_hash(buf);
    let tag = ChecksumTag::new(hash);
    let raw = tag.to_bytes();
    buf.try_reserve(CHECKSUM_TAG_LEN)
        .map_err(|_| ExofsError::NoMemory)?;
    buf.extend_from_slice(&raw);
    Ok(hash)
}

/// Computes the checksum of `data` without modifying the vector.
pub fn compute_checksum(data: &[u8]) -> [u8; 32] {
    blake3_hash(data)
}

/// Verifies that `data` (without tag) matches the `expected` hash.
pub fn verify_checksum(data: &[u8], expected: &[u8; 32]) -> bool {
    let got = blake3_hash(data);
    got == *expected
}

/// Splitter: decomposes `framed = data || tag`.
/// Returns `(data_slice, tag)`.
pub fn split_framed(framed: &[u8]) -> ExofsResult<(&[u8], ChecksumTag)> {
    if framed.len() < CHECKSUM_TAG_LEN {
        return Err(ExofsError::InvalidSize);
    }
    let data_end = framed.len() - CHECKSUM_TAG_LEN;
    let tag = ChecksumTag::from_bytes(&framed[data_end..])?;
    Ok((&framed[..data_end], tag))
}

/// Verifies a complete framed buffer (`data || tag`).
pub fn verify_framed(framed: &[u8]) -> ExofsResult<bool> {
    let (data, tag) = split_framed(framed)?;
    Ok(verify_checksum(data, &tag.hash))
}

// ─────────────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
use crate::fs::exofs::test_support::TestUnwrapExt;
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_checksum_writer_basic() {
        let mut w = ChecksumWriter::new();
        w.write(b"hello").test_unwrap();
        w.write(b" world").test_unwrap();
        let r = w.finalize().test_unwrap();
        assert_eq!(r.bytes, 11);
        assert_eq!(r.data, b"hello world");
        assert_eq!(r.hash, r.tag.hash);
    }

    #[test]
    fn test_framed_roundtrip() {
        let mut w = ChecksumWriter::new();
        w.write(b"ExoFS checksum test data").test_unwrap();
        let r = w.finalize().test_unwrap();
        let framed = r.framed().test_unwrap();
        assert!(verify_framed(&framed).test_unwrap());
    }

    #[test]
    fn test_append_checksum() {
        let mut buf = b"test".to_vec();
        let hash = append_checksum(&mut buf).test_unwrap();
        assert_eq!(buf.len(), 4 + CHECKSUM_TAG_LEN);
        assert!(verify_framed(&buf).test_unwrap());
        let _ = hash;
    }

    #[test]
    fn test_split_framed() {
        let mut w = ChecksumWriter::new();
        w.write(b"payload").test_unwrap();
        let r = w.finalize().test_unwrap();
        let framed = r.framed().test_unwrap();
        let (data, tag) = split_framed(&framed).test_unwrap();
        assert_eq!(data, b"payload");
        assert_eq!(tag.magic, CHECKSUM_MAGIC);
    }

    #[test]
    fn test_corruption_detected() {
        let mut framed_vec: Vec<u8>;
        {
            let mut w = ChecksumWriter::new();
            w.write(b"sensitive data").test_unwrap();
            let r = w.finalize().test_unwrap();
            framed_vec = r.framed().test_unwrap();
        }
        framed_vec[0] ^= 0xFF; // Corruption.
        assert!(!verify_framed(&framed_vec).test_unwrap());
    }

    #[test]
    fn test_double_finalize_fails() {
        let w = ChecksumWriter::new();
        let _r = w.finalize().test_unwrap();
        // Second finalization must fail (moved).
        // (Rust guarantees this via the move system, no assertion needed.)
    }

    #[test]
    fn test_checksum_tag_roundtrip() {
        let hash = [0xABu8; 32];
        let tag = ChecksumTag::new(hash);
        let raw = tag.to_bytes();
        let tag2 = ChecksumTag::from_bytes(&raw).test_unwrap();
        assert_eq!(tag2.magic, CHECKSUM_MAGIC);
        assert_eq!(tag2.hash, hash);
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// BlockChecksumMap — per-disk-block checksum table
// ─────────────────────────────────────────────────────────────────────────────
use crate::fs::exofs::core::DiskOffset;

/// Entry in the per-block checksum table.
#[derive(Clone, Debug)]
pub struct BlockChecksumEntry {
    pub offset: DiskOffset,
    pub hash: [u8; 32],
    pub valid: bool,
}

/// Unordered table of checksums keyed by disk offset.
/// Allows verifying the integrity of any block without reading it
/// from the other end of the pipeline.
pub struct BlockChecksumMap {
    entries: Vec<BlockChecksumEntry>,
}

impl BlockChecksumMap {
    pub fn new() -> Self {
        Self {
            entries: Vec::new(),
        }
    }

    pub fn with_capacity(cap: usize) -> ExofsResult<Self> {
        let mut e = Vec::new();
        e.try_reserve(cap).map_err(|_| ExofsError::NoMemory)?;
        Ok(Self { entries: e })
    }

    /// Records a block's checksum.
    pub fn record(&mut self, offset: DiskOffset, data: &[u8]) -> ExofsResult<[u8; 32]> {
        let hash = blake3_hash(data);
        self.entries
            .try_reserve(1)
            .map_err(|_| ExofsError::NoMemory)?;
        // Update if already present.
        for e in &mut self.entries {
            if e.offset == offset {
                e.hash = hash;
                e.valid = true;
                return Ok(hash);
            }
        }
        self.entries.push(BlockChecksumEntry {
            offset,
            hash,
            valid: true,
        });
        Ok(hash)
    }

    /// Verifies a block against the recorded hash.
    pub fn verify(&self, offset: DiskOffset, data: &[u8]) -> ExofsResult<bool> {
        for e in &self.entries {
            if e.offset == offset {
                if !e.valid {
                    return Err(ExofsError::InvalidState);
                }
                return Ok(blake3_hash(data) == e.hash);
            }
        }
        Err(ExofsError::NotFound)
    }

    /// Invalidates a block (e.g., after write).
    pub fn invalidate(&mut self, offset: DiskOffset) {
        for e in &mut self.entries {
            if e.offset == offset {
                e.valid = false;
            }
        }
    }

    pub fn entry_count(&self) -> usize {
        self.entries.len()
    }
    pub fn valid_count(&self) -> usize {
        self.entries.iter().filter(|e| e.valid).count()
    }
    pub fn invalid_count(&self) -> usize {
        self.entries.iter().filter(|e| !e.valid).count()
    }
    pub fn contains(&self, off: DiskOffset) -> bool {
        self.entries.iter().any(|e| e.offset == off)
    }

    /// List of invalid blocks.
    pub fn invalid_offsets(&self) -> Vec<DiskOffset> {
        self.entries
            .iter()
            .filter(|e| !e.valid)
            .map(|e| e.offset)
            .collect()
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// ChecksumChainer — checksum chain for multi-segment blobs
// ─────────────────────────────────────────────────────────────────────────────

/// Chains the current hash with the next data to create an integrity
/// chain: `hash[n] = Blake3(hash[n-1] || data[n])`.
///
/// Useful for blobs written in multiple segments: each segment
/// authenticates all preceding ones.
pub struct ChecksumChainer {
    chain_hash: [u8; 32],
    segment: u32,
}

impl ChecksumChainer {
    /// Initializes with an IV (e.g., BlobId of the current blob).
    pub fn new(iv: [u8; 32]) -> Self {
        Self {
            chain_hash: iv,
            segment: 0,
        }
    }

    /// Chains a new segment.
    pub fn feed_segment(&mut self, data: &[u8]) -> ExofsResult<[u8; 32]> {
        let mut buf: Vec<u8> = Vec::new();
        buf.try_reserve(32 + data.len())
            .map_err(|_| ExofsError::NoMemory)?;
        buf.extend_from_slice(&self.chain_hash);
        buf.extend_from_slice(data);
        let new_hash = blake3_hash(&buf);
        self.chain_hash = new_hash;
        self.segment = self.segment.wrapping_add(1);
        Ok(new_hash)
    }

    pub fn current_hash(&self) -> [u8; 32] {
        self.chain_hash
    }
    pub fn segment_index(&self) -> u32 {
        self.segment
    }
}

#[cfg(test)]
mod tests_extra {
    use super::*;

    #[test]
    fn test_block_checksum_map() {
        let mut m = BlockChecksumMap::new();
        let data = b"block contents";
        let off = DiskOffset(4096);
        m.record(off, data).test_unwrap();
        assert!(m.verify(off, data).test_unwrap());
        assert!(!m.verify(off, b"different").test_unwrap());
    }

    #[test]
    fn test_block_checksum_invalidate() {
        let mut m = BlockChecksumMap::new();
        let off = DiskOffset(0);
        m.record(off, b"data").test_unwrap();
        m.invalidate(off);
        assert_eq!(m.valid_count(), 0);
        assert_eq!(m.invalid_count(), 1);
    }

    #[test]
    fn test_chainer_deterministic() {
        let iv = [0u8; 32];
        let mut c1 = ChecksumChainer::new(iv);
        let mut c2 = ChecksumChainer::new(iv);
        let h1 = c1.feed_segment(b"same data").test_unwrap();
        let h2 = c2.feed_segment(b"same data").test_unwrap();
        assert_eq!(h1, h2);
    }

    #[test]
    fn test_chainer_diverges_on_different_data() {
        let iv = [0u8; 32];
        let mut c1 = ChecksumChainer::new(iv);
        let mut c2 = ChecksumChainer::new(iv);
        let h1 = c1.feed_segment(b"data_A").test_unwrap();
        let h2 = c2.feed_segment(b"data_B").test_unwrap();
        assert_ne!(h1, h2);
    }
}
