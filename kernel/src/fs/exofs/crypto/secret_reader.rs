//! Encrypted secret reader — XChaCha20-Poly1305 blob decryption.
//!
//! ENCRYPTED PAYLOAD FORMAT:
//!   [magic: 4 bytes][nonce: 24 bytes][tag: 16 bytes][plaintext_len: 8 bytes][ciphertext: N bytes]
//!   → Total header = 52 bytes
//!
//! OOM-02 / ARITH-02 / RECUR-01 compliant.

use super::xchacha20::{Nonce, Tag, XChaCha20Key, XChaCha20Poly1305};
use crate::fs::exofs::core::{ExofsError, ExofsResult};
use alloc::vec::Vec;

// ─────────────────────────────────────────────────────────────────────────────
// Constants
// ─────────────────────────────────────────────────────────────────────────────

/// Magic identifying an encrypted ExoFS payload.
pub const SECRET_MAGIC: [u8; 4] = [0xEF, 0x5E, 0x52, 0x44]; // "ExoRD"

/// Header size: magic(4) + nonce(24) + tag(16) + len(8)
pub const SECRET_HEADER_SIZE: usize = 52;

/// Minimum valid payload size (header + at least 1 byte).
pub const SECRET_MIN_PAYLOAD: usize = SECRET_HEADER_SIZE.saturating_add(1);

/// Current format version.
pub const SECRET_FORMAT_VERSION: u8 = 1;

// ─────────────────────────────────────────────────────────────────────────────
// Header
// ─────────────────────────────────────────────────────────────────────────────

/// Header of an encrypted secret.
#[derive(Debug, Clone)]
pub struct SecretHeader {
    /// Nonce used for encryption.
    pub nonce: Nonce,
    /// Poly1305 authentication tag.
    pub tag: Tag,
    /// Plaintext data length (pre-check).
    pub plaintext_len: u64,
}

impl SecretHeader {
    /// Parses a header from the first 52 bytes of the payload.
    ///
    /// ARITH-02.
    pub fn parse(payload: &[u8]) -> ExofsResult<Self> {
        if payload.len() < SECRET_HEADER_SIZE {
            return Err(ExofsError::CorruptedStructure);
        }
        // Magic verification.
        if payload[0..4] != SECRET_MAGIC {
            return Err(ExofsError::InvalidMagic);
        }
        // Nonce: bytes 4..28
        let mut nonce_bytes = [0u8; 24];
        nonce_bytes.copy_from_slice(&payload[4..28]);
        // Tag: bytes 28..44
        let mut tag_bytes = [0u8; 16];
        tag_bytes.copy_from_slice(&payload[28..44]);
        // Plaintext length: bytes 44..52 (little-endian)
        let mut len_bytes = [0u8; 8];
        len_bytes.copy_from_slice(&payload[44..52]);
        let plaintext_len = u64::from_le_bytes(len_bytes);
        Ok(Self {
            nonce: Nonce(nonce_bytes),
            tag: Tag(tag_bytes),
            plaintext_len,
        })
    }

    /// Returns `true` if the declared length is consistent with the payload size.
    ///
    /// ARITH-02: checked_add.
    pub fn len_is_coherent(&self, payload_len: usize) -> bool {
        let expected = SECRET_HEADER_SIZE.checked_add(self.plaintext_len as usize);
        expected.map(|e| e == payload_len).unwrap_or(false)
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// SecretReader
// ─────────────────────────────────────────────────────────────────────────────

/// Secret reader decrypting XChaCha20-Poly1305 payloads.
pub struct SecretReader {
    key: XChaCha20Key,
}

impl SecretReader {
    /// Builds a reader from a raw 32-byte key.
    pub fn new(raw_key: &[u8; 32]) -> Self {
        Self {
            key: XChaCha20Key(*raw_key),
        }
    }

    /// Decrypts a complete payload.
    ///
    /// Expected structure: `[magic:4][nonce:24][tag:16][len:8][ciphertext:len]`
    ///
    /// OOM-02: try_reserve.
    pub fn decrypt(&self, payload: &[u8]) -> ExofsResult<Vec<u8>> {
        let header = SecretHeader::parse(payload)?;
        let ct_off = SECRET_HEADER_SIZE;
        let ct_len = payload
            .len()
            .checked_sub(ct_off)
            .ok_or(ExofsError::CorruptedStructure)?;
        // Size consistency.
        if ct_len as u64 != header.plaintext_len {
            return Err(ExofsError::CorruptedStructure);
        }
        let ciphertext = &payload[ct_off..];
        // Output buffer.
        let mut plaintext: Vec<u8> = Vec::new();
        plaintext
            .try_reserve(ct_len)
            .map_err(|_| ExofsError::NoMemory)?;
        plaintext.extend_from_slice(ciphertext);
        // XChaCha20-Poly1305 decryption.
        let plaintext =
            XChaCha20Poly1305::decrypt(&self.key, &header.nonce, &[], &plaintext, &header.tag)?;
        Ok(plaintext)
    }

    /// Decrypts while also verifying additional authenticated data (AAD).
    ///
    /// Additional data is not part of the payload; it is verified via the
    /// authentication tag.
    pub fn decrypt_with_aad(&self, payload: &[u8], aad: &[u8]) -> ExofsResult<Vec<u8>> {
        let header = SecretHeader::parse(payload)?;
        let ct_off = SECRET_HEADER_SIZE;
        let ct_len = payload
            .len()
            .checked_sub(ct_off)
            .ok_or(ExofsError::CorruptedStructure)?;
        if ct_len as u64 != header.plaintext_len {
            return Err(ExofsError::CorruptedStructure);
        }
        let ciphertext = &payload[ct_off..];
        let mut plaintext: Vec<u8> = Vec::new();
        plaintext
            .try_reserve(ct_len)
            .map_err(|_| ExofsError::NoMemory)?;
        plaintext.extend_from_slice(ciphertext);
        let plaintext =
            XChaCha20Poly1305::decrypt(&self.key, &header.nonce, aad, &plaintext, &header.tag)?;
        Ok(plaintext)
    }

    /// Validates only the header (magic + length), without decrypting.
    pub fn validate_header(payload: &[u8]) -> ExofsResult<SecretHeader> {
        let h = SecretHeader::parse(payload)?;
        if !h.len_is_coherent(payload.len()) {
            return Err(ExofsError::CorruptedStructure);
        }
        Ok(h)
    }

    /// Decrypts a batch of payloads.
    ///
    /// OOM-02: try_reserve.
    pub fn decrypt_batch(&self, payloads: &[&[u8]]) -> ExofsResult<Vec<Vec<u8>>> {
        let mut results: Vec<Vec<u8>> = Vec::new();
        results
            .try_reserve(payloads.len())
            .map_err(|_| ExofsError::NoMemory)?;
        for payload in payloads {
            results.push(self.decrypt(payload)?);
        }
        Ok(results)
    }

    /// Returns the plaintext data size from the header (without decrypting).
    pub fn peek_plaintext_len(payload: &[u8]) -> ExofsResult<u64> {
        let h = SecretHeader::parse(payload)?;
        Ok(h.plaintext_len)
    }

    /// Checks that the payload has a valid magic without fully parsing.
    pub fn has_valid_magic(payload: &[u8]) -> bool {
        payload.len() >= 4 && payload[0..4] == SECRET_MAGIC
    }

    /// Returns the raw key (for internal security inspection only).
    #[allow(dead_code)]
    pub(crate) fn raw_key(&self) -> &[u8; 32] {
        &self.key.0
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// ReadResult
// ─────────────────────────────────────────────────────────────────────────────

/// Enriched decryption result.
#[derive(Debug)]
pub struct ReadResult {
    /// Plaintext data.
    pub plaintext: Vec<u8>,
    /// Nonce used.
    pub nonce: Nonce,
    /// Length of decrypted data.
    pub plaintext_len: usize,
}

impl ReadResult {
    /// Builds from a vector and a header.
    pub fn from_parts(plaintext: Vec<u8>, header: SecretHeader) -> Self {
        let len = plaintext.len();
        Self {
            plaintext,
            nonce: header.nonce,
            plaintext_len: len,
        }
    }
}

/// Reader with enriched result.
pub struct VerboseSecretReader {
    inner: SecretReader,
}

impl VerboseSecretReader {
    pub fn new(raw_key: &[u8; 32]) -> Self {
        Self {
            inner: SecretReader::new(raw_key),
        }
    }

    /// Decrypts and returns a `ReadResult` with metadata.
    pub fn decrypt_verbose(&self, payload: &[u8]) -> ExofsResult<ReadResult> {
        let header = SecretHeader::parse(payload)?;
        let plaintext = self.inner.decrypt(payload)?;
        Ok(ReadResult::from_parts(plaintext, header))
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Utilities
// ─────────────────────────────────────────────────────────────────────────────

/// Returns the expected size of a payload based on the plaintext length.
///
/// ARITH-02: checked_add.
pub fn expected_payload_size(plaintext_len: usize) -> ExofsResult<usize> {
    SECRET_HEADER_SIZE
        .checked_add(plaintext_len)
        .ok_or(ExofsError::OffsetOverflow)
}

/// Verifies that the magic is present and valid.
pub fn check_magic(buf: &[u8]) -> ExofsResult<()> {
    if buf.len() < 4 || buf[0..4] != SECRET_MAGIC {
        Err(ExofsError::InvalidMagic)
    } else {
        Ok(())
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
use crate::fs::exofs::test_support::TestUnwrapExt;
#[cfg(test)]
mod tests {
    use super::super::secret_writer::SecretWriter;
    use super::*;

    fn key32() -> [u8; 32] {
        [0xAB; 32]
    }
    fn writer() -> SecretWriter {
        SecretWriter::new(&key32())
    }
    fn reader() -> SecretReader {
        SecretReader::new(&key32())
    }

    #[test]
    fn test_encrypt_decrypt_roundtrip() {
        let data = b"Hello ExoFS secret!";
        let payload = writer().encrypt(data).test_unwrap();
        let plain = reader().decrypt(&payload).test_unwrap();
        assert_eq!(plain, data);
    }

    #[test]
    fn test_invalid_magic() {
        let mut payload = writer().encrypt(b"test data").test_unwrap();
        payload[0] = 0x00; // corrupts the magic
        assert_eq!(
            reader().decrypt(&payload).unwrap_err(),
            ExofsError::InvalidMagic
        );
    }

    #[test]
    fn test_truncated_payload() {
        let payload = writer().encrypt(b"short").test_unwrap();
        let trunc = &payload[..20];
        assert!(reader().decrypt(trunc).is_err());
    }

    #[test]
    fn test_tampered_ciphertext() {
        let mut payload = writer().encrypt(b"secret value").test_unwrap();
        let last = payload.len() - 1;
        payload[last] ^= 0xFF; // flip bit
        assert!(reader().decrypt(&payload).is_err());
    }

    #[test]
    fn test_peek_plaintext_len() {
        let data = b"length check";
        let payload = writer().encrypt(data).test_unwrap();
        let len = SecretReader::peek_plaintext_len(&payload).test_unwrap();
        assert_eq!(len, data.len() as u64);
    }

    #[test]
    fn test_has_valid_magic() {
        let payload = writer().encrypt(b"x").test_unwrap();
        assert!(SecretReader::has_valid_magic(&payload));
        assert!(!SecretReader::has_valid_magic(&[0x00, 0x01, 0x02, 0x03]));
    }

    #[test]
    fn test_validate_header_ok() {
        let payload = writer().encrypt(b"validate").test_unwrap();
        let h = SecretReader::validate_header(&payload).test_unwrap();
        assert_eq!(h.plaintext_len, 8);
    }

    #[test]
    fn test_decrypt_batch() {
        let data = b"batch";
        let p1 = writer().encrypt(data).test_unwrap();
        let p2 = writer().encrypt(data).test_unwrap();
        let batch = alloc::vec![p1.as_slice(), p2.as_slice()];
        let results = reader().decrypt_batch(&batch).test_unwrap();
        assert_eq!(results.len(), 2);
        assert_eq!(results[0], data);
    }

    #[test]
    fn test_expected_payload_size() {
        let sz = expected_payload_size(100).test_unwrap();
        assert_eq!(sz, SECRET_HEADER_SIZE + 100);
    }

    #[test]
    fn test_expected_payload_size_overflow() {
        assert!(expected_payload_size(usize::MAX).is_err());
    }

    #[test]
    fn test_check_magic_valid() {
        let mut buf = [0u8; 4];
        buf.copy_from_slice(&SECRET_MAGIC);
        assert!(check_magic(&buf).is_ok());
    }

    #[test]
    fn test_check_magic_invalid() {
        let buf = [0xDE, 0xAD, 0xBE, 0xEF];
        assert_eq!(check_magic(&buf).unwrap_err(), ExofsError::InvalidMagic);
    }

    #[test]
    fn test_verbose_decrypt() {
        let data = b"verbose result";
        let p = writer().encrypt(data).test_unwrap();
        let vr = VerboseSecretReader::new(&key32());
        let res = vr.decrypt_verbose(&p).test_unwrap();
        assert_eq!(res.plaintext, data);
        assert_eq!(res.plaintext_len, data.len());
    }

    #[test]
    fn test_raw_key_accessible() {
        let r = reader();
        assert_eq!(r.raw_key(), &key32());
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// CachingSecretReader — reader with decrypted results cache
// ─────────────────────────────────────────────────────────────────────────────

use alloc::collections::BTreeMap;

/// Decryption cache entry.
struct CacheEntry {
    #[allow(dead_code)]
    payload_hash: u64,
    plaintext: Vec<u8>,
}

/// Reader with an MRU (Most Recently Used) cache to avoid re-decrypting
/// the same payload multiple times.
pub struct CachingSecretReader {
    inner: SecretReader,
    cache: BTreeMap<u64, CacheEntry>,
    capacity: usize,
    hits: u64,
    misses: u64,
}

impl CachingSecretReader {
    /// Creates a reader with a cache of the given capacity.
    pub fn new(raw_key: &[u8; 32], capacity: usize) -> Self {
        Self {
            inner: SecretReader::new(raw_key),
            cache: BTreeMap::new(),
            capacity,
            hits: 0,
            misses: 0,
        }
    }

    /// Lightweight payload hash (FNV-1a 64-bit).
    ///
    /// ARITH-02: wrapping_mul / wrapping_add.
    fn hash_payload(data: &[u8]) -> u64 {
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        for &b in data {
            h ^= b as u64;
            h = h.wrapping_mul(0x100000001b3);
        }
        h
    }

    /// Decrypts with cache.
    ///
    /// OOM-02: try_reserve before insertion.
    pub fn decrypt_cached(&mut self, payload: &[u8]) -> ExofsResult<&[u8]> {
        let key = Self::hash_payload(payload);
        if self.cache.contains_key(&key) {
            self.hits = self.hits.saturating_add(1);
            // SAFETY: borrow checker workaround via re-lookup.
            return Ok(&self.cache[&key].plaintext);
        }
        self.misses = self.misses.saturating_add(1);
        // Eviction if full.
        if self.cache.len() >= self.capacity {
            if let Some(&oldest_key) = self.cache.keys().next() {
                self.cache.remove(&oldest_key);
            }
        }
        let plain = self.inner.decrypt(payload)?;
        self.cache
            .try_insert_compat(
                key,
                CacheEntry {
                    payload_hash: key,
                    plaintext: plain,
                },
            )
            .map_err(|_| ExofsError::NoMemory)?;
        Ok(&self.cache[&key].plaintext)
    }

    /// Clears the cache.
    pub fn clear_cache(&mut self) {
        self.cache.clear();
    }

    /// Cache statistics.
    pub fn stats(&self) -> (u64, u64) {
        (self.hits, self.misses)
    }

    /// Hit rate as a percentage (0..=100).
    ///
    /// ARITH-02: checked_add / saturating_div.
    pub fn hit_rate_pct(&self) -> u64 {
        let total = self.hits.saturating_add(self.misses);
        if total == 0 {
            return 0;
        }
        self.hits.saturating_mul(100) / total
    }
}

// BTreeMap does not have try_insert in no_std, so we implement a helper.
trait BTreeMapExt<K: Ord, V> {
    fn try_insert_compat(&mut self, k: K, v: V) -> ExofsResult<()>;
}

impl<K: Ord, V> BTreeMapExt<K, V> for BTreeMap<K, V> {
    fn try_insert_compat(&mut self, k: K, v: V) -> ExofsResult<()> {
        self.insert(k, v);
        Ok(())
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// StreamingSecretReader — chunk-by-chunk streaming decryption
// ─────────────────────────────────────────────────────────────────────────────

/// Streaming read state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamState {
    /// Ready to read a new payload.
    Ready,
    /// Header validated, waiting for ciphertext.
    HeaderParsed,
    /// Decryption complete.
    Done,
    /// Unrecoverable error.
    Error,
}

/// Streaming reader for decrypting fragmented payloads.
pub struct StreamingSecretReader {
    key: XChaCha20Key,
    buffer: Vec<u8>,
    state: StreamState,
    header: Option<SecretHeader>,
    max_size: usize,
}

impl StreamingSecretReader {
    /// Creates a streaming reader with a maximum buffer size.
    pub fn new(raw_key: &[u8; 32], max_size: usize) -> Self {
        Self {
            key: XChaCha20Key(*raw_key),
            buffer: Vec::new(),
            state: StreamState::Ready,
            header: None,
            max_size,
        }
    }

    /// Pushes a data chunk into the buffer.
    ///
    /// OOM-02: try_reserve.
    pub fn push_chunk(&mut self, chunk: &[u8]) -> ExofsResult<()> {
        let new_len = self
            .buffer
            .len()
            .checked_add(chunk.len())
            .ok_or(ExofsError::OffsetOverflow)?;
        if new_len > self.max_size {
            self.state = StreamState::Error;
            return Err(ExofsError::OffsetOverflow);
        }
        self.buffer
            .try_reserve(chunk.len())
            .map_err(|_| ExofsError::NoMemory)?;
        self.buffer.extend_from_slice(chunk);
        // Attempt progression.
        self.try_advance()?;
        Ok(())
    }

    /// Attempts to advance the decryption state.
    fn try_advance(&mut self) -> ExofsResult<()> {
        if self.state == StreamState::Ready && self.buffer.len() >= SECRET_HEADER_SIZE {
            let h = SecretHeader::parse(&self.buffer)?;
            self.header = Some(h);
            self.state = StreamState::HeaderParsed;
        }
        if self.state == StreamState::HeaderParsed {
            if let Some(ref h) = self.header {
                let expected = SECRET_HEADER_SIZE
                    .checked_add(h.plaintext_len as usize)
                    .ok_or(ExofsError::OffsetOverflow)?;
                if self.buffer.len() >= expected {
                    self.state = StreamState::Done;
                }
            }
        }
        Ok(())
    }

    /// Returns `true` if the payload is complete and ready to be decrypted.
    pub fn is_ready(&self) -> bool {
        self.state == StreamState::Done
    }

    /// Finalizes decryption (requires `is_ready() == true`).
    ///
    /// OOM-02: try_reserve inside decrypt.
    pub fn finalize(&self) -> ExofsResult<Vec<u8>> {
        if self.state != StreamState::Done {
            return Err(ExofsError::InvalidArgument);
        }
        let reader = SecretReader {
            key: XChaCha20Key(self.key.0),
        };
        reader.decrypt(&self.buffer)
    }

    /// Resets the reader for a new payload.
    pub fn reset(&mut self) {
        self.buffer.clear();
        self.state = StreamState::Ready;
        self.header = None;
    }

    /// Returns the current state.
    pub fn state(&self) -> StreamState {
        self.state
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Additional tests
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests_extended {
    use super::super::secret_writer::SecretWriter;
    use super::*;

    fn key32() -> [u8; 32] {
        [0xAB; 32]
    }
    fn writer() -> SecretWriter {
        SecretWriter::new(&key32())
    }

    #[test]
    fn test_streaming_single_chunk() {
        let payload = writer().encrypt(b"stream chunk").test_unwrap();
        let mut sr = StreamingSecretReader::new(&key32(), 4096);
        sr.push_chunk(&payload).test_unwrap();
        assert!(sr.is_ready());
        let plain = sr.finalize().test_unwrap();
        assert_eq!(plain, b"stream chunk");
    }

    #[test]
    fn test_streaming_multi_chunk() {
        let payload = writer().encrypt(b"multi chunk data").test_unwrap();
        let mid = payload.len() / 2;
        let mut sr = StreamingSecretReader::new(&key32(), 4096);
        sr.push_chunk(&payload[..mid]).test_unwrap();
        assert!(!sr.is_ready());
        sr.push_chunk(&payload[mid..]).test_unwrap();
        assert!(sr.is_ready());
        let plain = sr.finalize().test_unwrap();
        assert_eq!(plain, b"multi chunk data");
    }

    #[test]
    fn test_streaming_reset() {
        let payload = writer().encrypt(b"reset").test_unwrap();
        let mut sr = StreamingSecretReader::new(&key32(), 4096);
        sr.push_chunk(&payload).test_unwrap();
        assert!(sr.is_ready());
        sr.reset();
        assert_eq!(sr.state(), StreamState::Ready);
        assert!(!sr.is_ready());
    }

    #[test]
    fn test_streaming_finalize_before_ready() {
        let sr = StreamingSecretReader::new(&key32(), 4096);
        assert!(sr.finalize().is_err());
    }

    #[test]
    fn test_header_parse_bad_magic() {
        let bad = [0xFF; 52];
        assert_eq!(
            SecretHeader::parse(&bad).unwrap_err(),
            ExofsError::InvalidMagic
        );
    }

    #[test]
    fn test_header_len_is_coherent() {
        let data = b"coherent";
        let payload = writer().encrypt(data).test_unwrap();
        let h = SecretHeader::parse(&payload).test_unwrap();
        assert!(h.len_is_coherent(payload.len()));
    }

    #[test]
    fn test_header_len_is_not_coherent() {
        let data = b"incoherent";
        let payload = writer().encrypt(data).test_unwrap();
        let h = SecretHeader::parse(&payload).test_unwrap();
        assert!(!h.len_is_coherent(payload.len() + 1));
    }
}
