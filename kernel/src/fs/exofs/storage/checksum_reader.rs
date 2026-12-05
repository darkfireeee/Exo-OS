// kernel/src/fs/exofs/storage/checksum_reader.rs
//
// ═══════════════════════════════════════════════════════════════════════════════
// Blake3 Checksum Reading and Verification — ExoFS
// Ring 0 · no_std · Exo-OS
// ═══════════════════════════════════════════════════════════════════════════════
//
// ChecksumReader reads a framed buffer `data || ChecksumTag`, verifies integrity
// via Blake3, and exposes the clean data slice if the hash is valid.
//
// ExoFS rules:
// - HDR-03  : magic + checksum verified BEFORE any payload access.
// - HASH-02 : verification covers RAW (uncompressed) data.

use crate::fs::exofs::core::blob_id::blake3_hash;
use crate::fs::exofs::core::{ExofsError, ExofsResult};
use crate::fs::exofs::storage::checksum_writer::{
    split_framed, verify_checksum, ChecksumTag, CHECKSUM_MAGIC, CHECKSUM_TAG_LEN,
};
use alloc::vec::Vec;

// ─────────────────────────────────────────────────────────────────────────────
// VerifyResult — verification result
// ─────────────────────────────────────────────────────────────────────────────

#[derive(Clone, Debug)]
pub struct VerifyResult {
    /// Verified raw data.
    pub data: Vec<u8>,
    /// Blake3 hash extracted from the tag.
    pub stored_hash: [u8; 32],
    /// Recomputed hash over the data.
    pub computed_hash: [u8; 32],
    /// Number of data bytes (excluding tag).
    pub data_bytes: u64,
}

impl VerifyResult {
    pub fn is_valid(&self) -> bool {
        self.stored_hash == self.computed_hash
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// ChecksumReader
// ─────────────────────────────────────────────────────────────────────────────

/// Reads and verifies a framed buffer `data || ChecksumTag`.
///
/// HDR-03: before any payload access, `magic` and `hash` are validated.
pub struct ChecksumReader<'a> {
    framed: &'a [u8],
}

impl<'a> ChecksumReader<'a> {
    /// Creates a reader over a framed buffer.
    /// HDR-03: magic is verified immediately.
    pub fn new(framed: &'a [u8]) -> ExofsResult<Self> {
        if framed.len() < CHECKSUM_TAG_LEN {
            return Err(ExofsError::InvalidSize);
        }
        // HDR-03: read magic BEFORE touching data.
        let tag_start = framed.len() - CHECKSUM_TAG_LEN;
        let magic = u32::from_le_bytes([
            framed[tag_start],
            framed[tag_start + 1],
            framed[tag_start + 2],
            framed[tag_start + 3],
        ]);
        if magic != CHECKSUM_MAGIC {
            return Err(ExofsError::BadMagic);
        }
        Ok(Self { framed })
    }

    // ── Verified data access ─────────────────────────────────────────────────

    /// Slice over the data (excluding tag).
    /// Returns an error if the checksum does not match.
    ///
    /// # Rule HDR-03: this function verifies the hash first before
    /// returning the data slice.
    pub fn data_verified(&self) -> ExofsResult<&[u8]> {
        let (data, tag) = split_framed(self.framed)?;
        let computed = blake3_hash(data);
        if computed != tag.hash {
            return Err(ExofsError::ChecksumMismatch);
        }
        Ok(data)
    }

    /// Returns a full VerifyResult.
    pub fn verify(&self) -> ExofsResult<VerifyResult> {
        let (data_slice, tag) = split_framed(self.framed)?;
        let computed = blake3_hash(data_slice);

        let mut data: Vec<u8> = Vec::new();
        data.try_reserve(data_slice.len())
            .map_err(|_| ExofsError::NoMemory)?;
        data.extend_from_slice(data_slice);

        Ok(VerifyResult {
            data,
            stored_hash: tag.hash,
            computed_hash: computed,
            data_bytes: data_slice.len() as u64,
        })
    }

    /// Slice over the data WITHOUT verifying the checksum.
    /// Use only if `data_verified()` has already been called.
    pub fn data_unchecked(&self) -> &[u8] {
        let tag_start = self.framed.len() - CHECKSUM_TAG_LEN;
        &self.framed[..tag_start]
    }

    /// Extracts the tag.
    pub fn tag(&self) -> ExofsResult<ChecksumTag> {
        let tag_start = self.framed.len() - CHECKSUM_TAG_LEN;
        ChecksumTag::from_bytes(&self.framed[tag_start..])
    }

    pub fn framed_len(&self) -> usize {
        self.framed.len()
    }
    pub fn data_len(&self) -> usize {
        self.framed.len() - CHECKSUM_TAG_LEN
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// ChecksumStreamVerifier — verification over a chunk stream
// ─────────────────────────────────────────────────────────────────────────────

/// Verifies a stream of chunks against an expected Blake3 hash.
///
/// Useful for verifying a multi-pass read without assembling the
/// full buffer in memory.
pub struct ChecksumStreamVerifier {
    accumulator: Vec<u8>,
    expected: [u8; 32],
    finalized: bool,
}

impl ChecksumStreamVerifier {
    pub fn new(expected: [u8; 32]) -> Self {
        Self {
            accumulator: Vec::new(),
            expected,
            finalized: false,
        }
    }

    /// Appends a data chunk to the stream.
    pub fn feed(&mut self, data: &[u8]) -> ExofsResult<()> {
        if self.finalized {
            return Err(ExofsError::InvalidState);
        }
        self.accumulator
            .try_reserve(data.len())
            .map_err(|_| ExofsError::NoMemory)?;
        self.accumulator.extend_from_slice(data);
        Ok(())
    }

    /// Finalizes verification.
    /// Returns `true` if the recomputed hash matches `expected`.
    pub fn finalize(&mut self) -> ExofsResult<bool> {
        if self.finalized {
            return Err(ExofsError::InvalidState);
        }
        self.finalized = true;
        let got = blake3_hash(&self.accumulator);
        Ok(got == self.expected)
    }

    pub fn bytes_fed(&self) -> u64 {
        self.accumulator.len() as u64
    }
    pub fn expected(&self) -> &[u8; 32] {
        &self.expected
    }
    pub fn is_finalized(&self) -> bool {
        self.finalized
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Utility functions (re-exported for convenience)
// ─────────────────────────────────────────────────────────────────────────────

/// Reads a framed buffer and returns only the data if valid.
///
/// Combines `ChecksumReader::new()` + `data_verified()`.
/// HDR-03: magic then hash verified before returning.
pub fn read_and_verify(framed: &[u8]) -> ExofsResult<Vec<u8>> {
    let reader = ChecksumReader::new(framed)?;
    let data = reader.data_verified()?;
    let mut out: Vec<u8> = Vec::new();
    out.try_reserve(data.len())
        .map_err(|_| ExofsError::NoMemory)?;
    out.extend_from_slice(data);
    Ok(out)
}

/// Verifies a framed buffer: returns `true` if intact, `false` if corrupted.
pub fn is_integrity_ok(framed: &[u8]) -> bool {
    match ChecksumReader::new(framed) {
        Ok(reader) => reader.data_verified().is_ok(),
        Err(_) => false,
    }
}

/// Extracts the hash stored in a frame without verifying data.
pub fn extract_hash(framed: &[u8]) -> ExofsResult<[u8; 32]> {
    let reader = ChecksumReader::new(framed)?;
    let tag = reader.tag()?;
    Ok(tag.hash)
}

/// Verifies that raw `data` matches a known `stored_hash`.
pub fn verify_raw(data: &[u8], stored_hash: &[u8; 32]) -> bool {
    verify_checksum(data, stored_hash)
}

/// Verifies that both slices have the same Blake3 hash.
pub fn hashes_match(a: &[u8], b: &[u8]) -> bool {
    blake3_hash(a) == blake3_hash(b)
}

// ─────────────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
use crate::fs::exofs::test_support::TestUnwrapExt;
#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::exofs::storage::checksum_writer::ChecksumWriter;

    fn make_framed(data: &[u8]) -> Vec<u8> {
        let mut w = ChecksumWriter::new();
        w.write(data).test_unwrap();
        let r = w.finalize().test_unwrap();
        r.framed().test_unwrap()
    }

    #[test]
    fn test_reader_valid() {
        let framed = make_framed(b"hello");
        let reader = ChecksumReader::new(&framed).test_unwrap();
        let data = reader.data_verified().test_unwrap();
        assert_eq!(data, b"hello");
    }

    #[test]
    fn test_reader_corrupted_magic() {
        let mut framed = make_framed(b"hello");
        // Corrupt the magic.
        let tag_pos = framed.len() - CHECKSUM_TAG_LEN;
        framed[tag_pos] ^= 0xFF;
        assert!(ChecksumReader::new(&framed).is_err());
    }

    #[test]
    fn test_reader_corrupted_data() {
        let mut framed = make_framed(b"hello world");
        framed[0] ^= 0x01; // Corruption in the payload.
        let reader = ChecksumReader::new(&framed).test_unwrap();
        assert!(reader.data_verified().is_err());
    }

    #[test]
    fn test_stream_verifier() {
        let data = b"chunk1chunk2chunk3";
        let expected = blake3_hash(data);
        let mut v = ChecksumStreamVerifier::new(expected);
        v.feed(b"chunk1").test_unwrap();
        v.feed(b"chunk2").test_unwrap();
        v.feed(b"chunk3").test_unwrap();
        assert!(v.finalize().test_unwrap());
    }

    #[test]
    fn test_stream_verifier_wrong() {
        let expected = [0u8; 32];
        let mut v = ChecksumStreamVerifier::new(expected);
        v.feed(b"data").test_unwrap();
        assert!(!v.finalize().test_unwrap());
    }

    #[test]
    fn test_read_and_verify() {
        let framed = make_framed(b"ExoFS integrity");
        let data = read_and_verify(&framed).test_unwrap();
        assert_eq!(&data, b"ExoFS integrity");
    }

    #[test]
    fn test_extract_hash() {
        let raw = b"some bytes";
        let framed = make_framed(raw);
        let hash = extract_hash(&framed).test_unwrap();
        let expect = blake3_hash(raw);
        assert_eq!(hash, expect);
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// ChecksumValidationReport — multi-block validation report
// ─────────────────────────────────────────────────────────────────────────────
use crate::fs::exofs::core::DiskOffset;

#[derive(Debug, Clone)]
pub struct BlockValidationResult {
    pub offset: DiskOffset,
    pub ok: bool,
    pub reason: Option<&'static str>,
}

#[derive(Debug)]
pub struct ChecksumValidationReport {
    pub results: Vec<BlockValidationResult>,
    pub ok_count: u64,
    pub fail_count: u64,
}

impl ChecksumValidationReport {
    pub fn new() -> Self {
        Self {
            results: Vec::new(),
            ok_count: 0,
            fail_count: 0,
        }
    }

    pub fn add_ok(&mut self, offset: DiskOffset) -> ExofsResult<()> {
        self.results
            .try_reserve(1)
            .map_err(|_| ExofsError::NoMemory)?;
        self.results.push(BlockValidationResult {
            offset,
            ok: true,
            reason: None,
        });
        self.ok_count = self.ok_count.saturating_add(1);
        Ok(())
    }

    pub fn add_fail(&mut self, offset: DiskOffset, reason: &'static str) -> ExofsResult<()> {
        self.results
            .try_reserve(1)
            .map_err(|_| ExofsError::NoMemory)?;
        self.results.push(BlockValidationResult {
            offset,
            ok: false,
            reason: Some(reason),
        });
        self.fail_count = self.fail_count.saturating_add(1);
        Ok(())
    }

    pub fn all_ok(&self) -> bool {
        self.fail_count == 0
    }
    pub fn total(&self) -> u64 {
        self.ok_count.saturating_add(self.fail_count)
    }

    pub fn error_offsets(&self) -> Vec<DiskOffset> {
        self.results
            .iter()
            .filter(|r| !r.ok)
            .map(|r| r.offset)
            .collect()
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// BatchFrameVerifier — verifies a batch of frames in one pass
// ─────────────────────────────────────────────────────────────────────────────

/// Verifies a batch of framed buffers `(offset, framed_data)`.
pub struct BatchFrameVerifier;

impl BatchFrameVerifier {
    pub fn verify_all(frames: &[(DiskOffset, &[u8])]) -> ExofsResult<ChecksumValidationReport> {
        let mut report = ChecksumValidationReport::new();

        for (offset, framed) in frames {
            match ChecksumReader::new(framed) {
                Err(_) => {
                    report.add_fail(*offset, "bad_magic")?;
                }
                Ok(reader) => match reader.data_verified() {
                    Ok(_) => {
                        report.add_ok(*offset)?;
                    }
                    Err(_) => {
                        report.add_fail(*offset, "checksum_mismatch")?;
                    }
                },
            }
        }
        Ok(report)
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// ReaderMode — strict vs permissive read mode
// ─────────────────────────────────────────────────────────────────────────────

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum VerifyMode {
    /// Error if checksum is invalid.
    Strict,
    /// Returns data even if checksum is invalid (forensic mode).
    Permissive,
}

/// Reads and returns data according to the verification mode.
pub fn read_with_mode(framed: &[u8], mode: VerifyMode) -> ExofsResult<(Vec<u8>, bool)> {
    if framed.len() < CHECKSUM_TAG_LEN {
        return Err(ExofsError::InvalidSize);
    }

    let tag_start = framed.len() - CHECKSUM_TAG_LEN;
    let magic = u32::from_le_bytes([
        framed[tag_start],
        framed[tag_start + 1],
        framed[tag_start + 2],
        framed[tag_start + 3],
    ]);

    if magic != CHECKSUM_MAGIC {
        return Err(ExofsError::BadMagic);
    }

    let data_slice = &framed[..tag_start];
    let tag = ChecksumTag::from_bytes(&framed[tag_start..])?;
    let computed = blake3_hash(data_slice);
    let valid = computed == tag.hash;

    if !valid && mode == VerifyMode::Strict {
        return Err(ExofsError::ChecksumMismatch);
    }

    let mut data: Vec<u8> = Vec::new();
    data.try_reserve(data_slice.len())
        .map_err(|_| ExofsError::NoMemory)?;
    data.extend_from_slice(data_slice);

    Ok((data, valid))
}

// ─────────────────────────────────────────────────────────────────────────────
// Additional tests
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests_extra {
    use super::*;
    use crate::fs::exofs::storage::checksum_writer::ChecksumWriter;

    fn make_framed(data: &[u8]) -> Vec<u8> {
        let mut w = ChecksumWriter::new();
        w.write(data).test_unwrap();
        w.finalize().test_unwrap().framed().test_unwrap()
    }

    #[test]
    fn test_batch_verifier_all_ok() {
        let f1 = make_framed(b"block1");
        let f2 = make_framed(b"block2");
        let frames = vec![
            (DiskOffset(0), f1.as_slice()),
            (DiskOffset(4096), f2.as_slice()),
        ];
        let report = BatchFrameVerifier::verify_all(&frames).test_unwrap();
        assert!(report.all_ok());
        assert_eq!(report.total(), 2);
    }

    #[test]
    fn test_batch_verifier_one_fail() {
        let mut f1 = make_framed(b"block1");
        f1[0] ^= 0xFF; // Corruption.
        let f2 = make_framed(b"block2");
        let frames = vec![
            (DiskOffset(0), f1.as_slice()),
            (DiskOffset(4096), f2.as_slice()),
        ];
        let report = BatchFrameVerifier::verify_all(&frames).test_unwrap();
        assert!(!report.all_ok());
        assert_eq!(report.fail_count, 1);
    }

    #[test]
    fn test_read_with_mode_strict() {
        let framed = make_framed(b"strict");
        let (data, valid) = read_with_mode(&framed, VerifyMode::Strict).test_unwrap();
        assert!(valid);
        assert_eq!(&data, b"strict");
    }

    #[test]
    fn test_read_with_mode_permissive_corrupt() {
        let mut framed = make_framed(b"permissive test");
        framed[0] ^= 0x01;
        let (_, valid) = read_with_mode(&framed, VerifyMode::Permissive).test_unwrap();
        assert!(!valid);
    }

    #[test]
    fn test_read_with_mode_strict_corrupt() {
        let mut framed = make_framed(b"strict test");
        framed[0] ^= 0x01;
        assert!(read_with_mode(&framed, VerifyMode::Strict).is_err());
    }
}
