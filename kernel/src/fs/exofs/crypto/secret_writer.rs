//! Encrypted secret writer — XChaCha20-Poly1305 blob encryption.
//!
//! GENERATED PAYLOAD FORMAT:
//!   [magic: 4 bytes][nonce: 24 bytes][tag: 16 bytes][plaintext_len: 8 bytes][ciphertext: N bytes]
//!   → Total header = 52 bytes.
//!
//! OOM-02 / ARITH-02 / RECUR-01 compliant.

use super::entropy::ENTROPY_POOL;
use super::key_derivation::KeyDerivation;
use super::secret_reader::SECRET_MAGIC;
use super::xchacha20::{Nonce, Tag, XChaCha20Key, XChaCha20Poly1305};
use crate::fs::exofs::core::{ExofsError, ExofsResult};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};

pub use super::secret_reader::SECRET_HEADER_SIZE;

/// Global monotonic nonce counter for `SecretWriter` (CRYPTO-03 / S-06).
static SECRET_WRITER_NONCE_COUNTER: AtomicU64 = AtomicU64::new(1);

/// Derives an XChaCha20 nonce (24B) via HKDF-SHA256 from an atomic counter.
///
/// Construction:
/// - `ikm = counter_le64`
/// - `salt = entropy_pool.random_32()`
/// - `info = "ExoFS-SecretWriter-Nonce-v1"`
fn derive_nonce_hkdf() -> ExofsResult<Nonce> {
    let counter = loop {
        let cur = SECRET_WRITER_NONCE_COUNTER.load(Ordering::SeqCst);
        if cur == u64::MAX {
            return Err(ExofsError::OffsetOverflow);
        }
        if SECRET_WRITER_NONCE_COUNTER
            .compare_exchange(cur, cur.wrapping_add(1), Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
        {
            break cur;
        }
        core::hint::spin_loop();
    };
    let ikm = counter.to_le_bytes();
    let salt = ENTROPY_POOL.random_32();
    let nonce_vec = KeyDerivation::hkdf(&salt, &ikm, b"ExoFS-SecretWriter-Nonce-v1", 24)?;
    if nonce_vec.len() != 24 {
        return Err(ExofsError::InternalError);
    }
    let mut nonce = [0u8; 24];
    nonce.copy_from_slice(&nonce_vec);
    Ok(Nonce(nonce))
}

// ─────────────────────────────────────────────────────────────────────────────
// Types
// ─────────────────────────────────────────────────────────────────────────────

/// Result of an encrypted write.
#[derive(Debug)]
pub struct SecretWriteResult {
    /// Payload ready to persist.
    pub payload: Vec<u8>,
    /// Nonce used.
    pub nonce: Nonce,
    /// Authentication tag.
    pub tag: Tag,
    /// Length of the original plaintext.
    pub plain_len: usize,
}

/// Encrypted blob with structured access to components.
#[derive(Debug, Clone)]
pub struct EncryptedBlob {
    /// Complete payload (header + ciphertext).
    pub raw: Vec<u8>,
    /// Internal identifier (assigned by caller).
    pub blob_id: u64,
    /// Plaintext data length.
    pub plain_len: u64,
}

impl EncryptedBlob {
    /// Returns a reference to the payload bytes.
    pub fn as_bytes(&self) -> &[u8] {
        &self.raw
    }

    /// Total payload size.
    pub fn payload_len(&self) -> usize {
        self.raw.len()
    }

    /// Returns the ciphertext size (excluding header).
    ///
    /// ARITH-02: saturating_sub.
    pub fn ciphertext_len(&self) -> usize {
        self.raw.len().saturating_sub(SECRET_HEADER_SIZE)
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Payload builder — public utility function
// ─────────────────────────────────────────────────────────────────────────────

/// Builds an encrypted payload from a key, nonce, tag, and ciphertext.
///
/// OOM-02: try_reserve.
/// ARITH-02: checked_add.
pub fn build_payload(nonce: &Nonce, tag: &Tag, ciphertext: &[u8]) -> ExofsResult<Vec<u8>> {
    let total = SECRET_HEADER_SIZE
        .checked_add(ciphertext.len())
        .ok_or(ExofsError::OffsetOverflow)?;
    let mut payload: Vec<u8> = Vec::new();
    payload
        .try_reserve(total)
        .map_err(|_| ExofsError::NoMemory)?;
    // Magic
    payload.extend_from_slice(&SECRET_MAGIC);
    // Nonce (24)
    payload.extend_from_slice(&nonce.0);
    // Tag (16)
    payload.extend_from_slice(&tag.0);
    // Plaintext length (8-byte little-endian)
    payload.extend_from_slice(&(ciphertext.len() as u64).to_le_bytes());
    // Ciphertext
    payload.extend_from_slice(ciphertext);
    Ok(payload)
}

// ─────────────────────────────────────────────────────────────────────────────
// SecretWriter
// ─────────────────────────────────────────────────────────────────────────────

/// Secret writer encrypting plaintext data into the ExoFS format.
pub struct SecretWriter {
    key: XChaCha20Key,
}

impl SecretWriter {
    /// Builds a writer from a raw 32-byte key.
    pub fn new(raw_key: &[u8; 32]) -> Self {
        Self {
            key: XChaCha20Key(*raw_key),
        }
    }

    /// Encrypts data and returns the payload ready to persist.
    ///
    /// Generates a random nonce via `ENTROPY_POOL`.
    /// OOM-02: try_reserve.
    pub fn encrypt(&self, plaintext: &[u8]) -> ExofsResult<Vec<u8>> {
        if plaintext.is_empty() {
            return Err(ExofsError::InvalidArgument);
        }
        let nonce = derive_nonce_hkdf()?;
        // Working buffer (copy of plaintext for in-place encryption).
        let mut buf: Vec<u8> = Vec::new();
        buf.try_reserve(plaintext.len())
            .map_err(|_| ExofsError::NoMemory)?;
        buf.extend_from_slice(plaintext);
        let (ciphertext, tag) = XChaCha20Poly1305::encrypt(&self.key, &nonce, &[], &buf)?;
        build_payload(&nonce, &tag, &ciphertext)
    }

    /// Encrypts with additional authenticated data (AAD).
    ///
    /// AAD is authenticated by the tag but not included in the payload.
    pub fn encrypt_with_aad(&self, plaintext: &[u8], aad: &[u8]) -> ExofsResult<Vec<u8>> {
        if plaintext.is_empty() {
            return Err(ExofsError::InvalidArgument);
        }
        let nonce = derive_nonce_hkdf()?;
        let mut buf: Vec<u8> = Vec::new();
        buf.try_reserve(plaintext.len())
            .map_err(|_| ExofsError::NoMemory)?;
        buf.extend_from_slice(plaintext);
        let (ciphertext, tag) = XChaCha20Poly1305::encrypt(&self.key, &nonce, aad, &buf)?;
        build_payload(&nonce, &tag, &ciphertext)
    }

    /// Encrypts and returns a `SecretWriteResult` with metadata.
    pub fn encrypt_verbose(&self, plaintext: &[u8]) -> ExofsResult<SecretWriteResult> {
        if plaintext.is_empty() {
            return Err(ExofsError::InvalidArgument);
        }
        let nonce = derive_nonce_hkdf()?;
        let plain_len = plaintext.len();
        let mut buf: Vec<u8> = Vec::new();
        buf.try_reserve(plain_len)
            .map_err(|_| ExofsError::NoMemory)?;
        buf.extend_from_slice(plaintext);
        let (ciphertext, tag) = XChaCha20Poly1305::encrypt(&self.key, &nonce, &[], &buf)?;
        let payload = build_payload(&nonce, &tag, &ciphertext)?;
        Ok(SecretWriteResult {
            payload,
            nonce,
            tag,
            plain_len,
        })
    }

    /// Encrypts a data slice and builds an `EncryptedBlob`.
    pub fn encrypt_as_blob(&self, plaintext: &[u8], blob_id: u64) -> ExofsResult<EncryptedBlob> {
        let plain_len = plaintext.len() as u64;
        let raw = self.encrypt(plaintext)?;
        Ok(EncryptedBlob {
            raw,
            blob_id,
            plain_len,
        })
    }

    /// Encrypts a batch of data.
    ///
    /// OOM-02: try_reserve.
    pub fn encrypt_batch(&self, items: &[&[u8]]) -> ExofsResult<Vec<Vec<u8>>> {
        let mut results: Vec<Vec<u8>> = Vec::new();
        results
            .try_reserve(items.len())
            .map_err(|_| ExofsError::NoMemory)?;
        for &item in items {
            results.push(self.encrypt(item)?);
        }
        Ok(results)
    }

    /// Returns the raw key (for internal security audit only).
    #[allow(dead_code)]
    pub(crate) fn raw_key(&self) -> &[u8; 32] {
        &self.key.0
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// SecretWriterPool — pool of reusable writers
// ─────────────────────────────────────────────────────────────────────────────

use alloc::collections::BTreeMap;

/// Identifier of a writer in the pool.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct WriterId(pub u64);

/// Pool of writers indexed by ID.
pub struct SecretWriterPool {
    writers: BTreeMap<WriterId, SecretWriter>,
    next_id: u64,
    capacity: usize,
}

impl SecretWriterPool {
    /// Creates a pool with maximum capacity.
    pub fn new(capacity: usize) -> Self {
        Self {
            writers: BTreeMap::new(),
            next_id: 1,
            capacity,
        }
    }

    /// Adds a writer and returns its ID.
    ///
    /// OOM-02: capacity check.
    pub fn add_writer(&mut self, raw_key: &[u8; 32]) -> ExofsResult<WriterId> {
        if self.writers.len() >= self.capacity {
            return Err(ExofsError::NoMemory);
        }
        let id = WriterId(self.next_id);
        self.next_id = self.next_id.saturating_add(1);
        self.writers.insert(id, SecretWriter::new(raw_key));
        Ok(id)
    }

    /// Returns a reference to a writer.
    pub fn get(&self, id: WriterId) -> ExofsResult<&SecretWriter> {
        self.writers.get(&id).ok_or(ExofsError::ObjectNotFound)
    }

    /// Encrypts via a writer from the pool.
    pub fn encrypt_with(&self, id: WriterId, plain: &[u8]) -> ExofsResult<Vec<u8>> {
        self.get(id)?.encrypt(plain)
    }

    /// Removes a writer from the pool.
    pub fn remove(&mut self, id: WriterId) {
        self.writers.remove(&id);
    }

    /// Number of active writers.
    pub fn len(&self) -> usize {
        self.writers.len()
    }

    /// Returns `true` if the pool is empty.
    pub fn is_empty(&self) -> bool {
        self.writers.is_empty()
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Utilities
// ─────────────────────────────────────────────────────────────────────────────

/// Computes the size of an encrypted payload from the plaintext data size.
///
/// ARITH-02: checked_add.
pub fn payload_size_for(plaintext_len: usize) -> ExofsResult<usize> {
    SECRET_HEADER_SIZE
        .checked_add(plaintext_len)
        .ok_or(ExofsError::OffsetOverflow)
}

/// Checks that a payload size is valid (header + at least 1 byte).
pub fn is_valid_payload_size(size: usize) -> bool {
    size > SECRET_HEADER_SIZE
}

// ─────────────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
use crate::fs::exofs::test_support::TestUnwrapExt;
#[cfg(test)]
mod tests {
    use super::super::secret_reader::SecretReader;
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
    fn test_encrypt_produces_payload() {
        let p = writer().encrypt(b"some data").test_unwrap();
        assert!(p.len() > SECRET_HEADER_SIZE);
    }

    #[test]
    fn test_encrypt_empty_data_fails() {
        assert_eq!(
            writer().encrypt(b"").unwrap_err(),
            ExofsError::InvalidArgument
        );
    }

    #[test]
    fn test_payload_starts_with_magic() {
        use super::super::secret_reader::SECRET_MAGIC;
        let p = writer().encrypt(b"magic check").test_unwrap();
        assert_eq!(&p[0..4], &SECRET_MAGIC);
    }

    #[test]
    fn test_encrypt_decrypt_roundtrip() {
        let data = b"roundtrip data";
        let payload = writer().encrypt(data).test_unwrap();
        let plain = reader().decrypt(&payload).test_unwrap();
        assert_eq!(plain, data);
    }

    #[test]
    fn test_encrypt_verbose_fields() {
        let res = writer().encrypt_verbose(b"verbose").test_unwrap();
        assert_eq!(res.plain_len, 7);
        assert!(!res.payload.is_empty());
    }

    #[test]
    fn test_encrypt_as_blob() {
        let blob = writer().encrypt_as_blob(b"blob data", 42).test_unwrap();
        assert_eq!(blob.blob_id, 42);
        assert_eq!(blob.plain_len, 9);
        assert_eq!(blob.ciphertext_len(), 9);
    }

    #[test]
    fn test_build_payload_structure() {
        use super::super::secret_reader::SECRET_MAGIC;
        let nonce = Nonce([0u8; 24]);
        let tag = Tag([0u8; 16]);
        let ct = &[0xAA; 10];
        let p = build_payload(&nonce, &tag, ct).test_unwrap();
        assert_eq!(p.len(), SECRET_HEADER_SIZE + 10);
        assert_eq!(&p[0..4], &SECRET_MAGIC);
    }

    #[test]
    fn test_payload_size_for_ok() {
        let sz = payload_size_for(100).test_unwrap();
        assert_eq!(sz, SECRET_HEADER_SIZE + 100);
    }

    #[test]
    fn test_payload_size_for_overflow() {
        assert!(payload_size_for(usize::MAX).is_err());
    }

    #[test]
    fn test_is_valid_payload_size() {
        assert!(!is_valid_payload_size(SECRET_HEADER_SIZE));
        assert!(is_valid_payload_size(SECRET_HEADER_SIZE + 1));
    }

    #[test]
    fn test_batch_encrypt() {
        let items: &[&[u8]] = &[b"one", b"two", b"three"];
        let results = writer().encrypt_batch(items).test_unwrap();
        assert_eq!(results.len(), 3);
        for (i, r) in results.iter().enumerate() {
            let plain = reader().decrypt(r).test_unwrap();
            assert_eq!(plain, items[i]);
        }
    }

    #[test]
    fn test_pool_add_and_encrypt() {
        let mut pool = SecretWriterPool::new(4);
        let id = pool.add_writer(&key32()).test_unwrap();
        let payload = pool.encrypt_with(id, b"pool test").test_unwrap();
        let plain = reader().decrypt(&payload).test_unwrap();
        assert_eq!(plain, b"pool test");
    }

    #[test]
    fn test_pool_capacity_limit() {
        let mut pool = SecretWriterPool::new(1);
        pool.add_writer(&key32()).test_unwrap();
        assert!(pool.add_writer(&key32()).is_err());
    }

    #[test]
    fn test_pool_remove() {
        let mut pool = SecretWriterPool::new(4);
        let id = pool.add_writer(&key32()).test_unwrap();
        assert_eq!(pool.len(), 1);
        pool.remove(id);
        assert_eq!(pool.len(), 0);
    }

    #[test]
    fn test_pool_get_missing() {
        let pool = SecretWriterPool::new(4);
        assert!(pool.get(WriterId(99)).is_err());
    }

    #[test]
    fn test_different_plaintexts_different_pay() {
        let p1 = writer().encrypt(b"aaa").test_unwrap();
        let p2 = writer().encrypt(b"bbb").test_unwrap();
        // The payloads are different (different data).
        assert_ne!(p1[SECRET_HEADER_SIZE..], p2[SECRET_HEADER_SIZE..]);
    }

    #[test]
    fn test_nonce_freshness() {
        // Two encryptions of the same plaintext generate different nonces.
        let p1 = writer().encrypt(b"same").test_unwrap();
        let p2 = writer().encrypt(b"same").test_unwrap();
        assert_ne!(&p1[4..28], &p2[4..28]);
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// SealedEnvelope — encrypted envelope with metadata
// ─────────────────────────────────────────────────────────────────────────────

/// Encrypted envelope representing an atomic unit of secret data.
#[derive(Debug, Clone)]
pub struct SealedEnvelope {
    /// Unique identifier of the envelope (assigned by the creator).
    pub envelope_id: u64,
    /// Application label (e.g., "user.password", "token.api").
    pub label: [u8; 32],
    /// Encrypted payload (ExoFS header + ciphertext).
    pub payload: Vec<u8>,
    /// Plaintext data size (for future allocation on the reader side).
    pub plain_len: u64,
    /// Creation tick (provided by caller).
    pub created_tick: u64,
}

impl SealedEnvelope {
    /// Returns the full payload size.
    pub fn payload_len(&self) -> usize {
        self.payload.len()
    }

    /// Returns the label as a slice up to the first 0 byte.
    pub fn label_str(&self) -> &[u8] {
        let end = self.label.iter().position(|&b| b == 0).unwrap_or(32);
        &self.label[..end]
    }
}

/// Envelope builder.
pub struct EnvelopeWriter {
    writer: SecretWriter,
    next_env: u64,
}

impl EnvelopeWriter {
    /// Creates a builder with the given key.
    pub fn new(raw_key: &[u8; 32]) -> Self {
        Self {
            writer: SecretWriter::new(raw_key),
            next_env: 1,
        }
    }

    /// Seals data into an envelope.
    ///
    /// `label` must fit in 32 bytes (truncated otherwise).
    /// OOM-02: delegated to `encrypt`.
    pub fn seal(
        &mut self,
        plaintext: &[u8],
        label: &[u8],
        created_tick: u64,
    ) -> ExofsResult<SealedEnvelope> {
        let payload = self.writer.encrypt(plaintext)?;
        let plain_len = plaintext.len() as u64;
        let envelope_id = self.next_env;
        self.next_env = self.next_env.saturating_add(1);
        let mut label_buf = [0u8; 32];
        let copy_len = label.len().min(32);
        label_buf[..copy_len].copy_from_slice(&label[..copy_len]);
        Ok(SealedEnvelope {
            envelope_id,
            label: label_buf,
            payload,
            plain_len,
            created_tick,
        })
    }

    /// Seals a batch of envelopes.
    ///
    /// OOM-02: try_reserve.
    pub fn seal_batch(
        &mut self,
        items: &[(&[u8], &[u8])], // (plaintext, label)
        created_tick: u64,
    ) -> ExofsResult<Vec<SealedEnvelope>> {
        let mut results: Vec<SealedEnvelope> = Vec::new();
        results
            .try_reserve(items.len())
            .map_err(|_| ExofsError::NoMemory)?;
        for &(pt, lbl) in items {
            results.push(self.seal(pt, lbl, created_tick)?);
        }
        Ok(results)
    }

    /// Identifier of the next envelope.
    pub fn next_envelope_id(&self) -> u64 {
        self.next_env
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Additional tests
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests_envelope {
    use super::super::secret_reader::SecretReader;
    use super::*;

    fn key32() -> [u8; 32] {
        [0xCD; 32]
    }
    fn reader() -> SecretReader {
        SecretReader::new(&key32())
    }

    #[test]
    fn test_seal_ok() {
        let mut w = EnvelopeWriter::new(&key32());
        let env = w.seal(b"secret data", b"test.label", 100).test_unwrap();
        assert_eq!(env.envelope_id, 1);
        assert_eq!(env.plain_len, 11);
        assert!(!env.payload.is_empty());
    }

    #[test]
    fn test_seal_decrypt() {
        let mut w = EnvelopeWriter::new(&key32());
        let env = w.seal(b"my secret", b"my.key", 0).test_unwrap();
        let plain = reader().decrypt(&env.payload).test_unwrap();
        assert_eq!(plain, b"my secret");
    }

    #[test]
    fn test_seal_label_truncation() {
        let mut w = EnvelopeWriter::new(&key32());
        let long_lbl = &[b'X'; 64];
        let env = w.seal(b"data", long_lbl, 0).test_unwrap();
        assert_eq!(env.label_str().len(), 32);
    }

    #[test]
    fn test_seal_increments_id() {
        let mut w = EnvelopeWriter::new(&key32());
        let e1 = w.seal(b"first", b"k1", 0).test_unwrap();
        let e2 = w.seal(b"second", b"k2", 0).test_unwrap();
        assert_eq!(e1.envelope_id, 1);
        assert_eq!(e2.envelope_id, 2);
    }

    #[test]
    fn test_seal_batch_ok() {
        let mut w = EnvelopeWriter::new(&key32());
        let items = [(b"aa" as &[u8], b"l1" as &[u8]), (b"bb", b"l2")];
        let results = w.seal_batch(&items, 0).test_unwrap();
        assert_eq!(results.len(), 2);
        let p0 = reader().decrypt(&results[0].payload).test_unwrap();
        assert_eq!(p0, b"aa");
    }

    #[test]
    fn test_payload_len_ok() {
        let mut w = EnvelopeWriter::new(&key32());
        let env = w.seal(b"x", b"k", 0).test_unwrap();
        assert_eq!(env.payload_len(), SECRET_HEADER_SIZE + 1);
    }

    #[test]
    fn test_label_str_no_null() {
        let mut w = EnvelopeWriter::new(&key32());
        let env = w.seal(b"data", b"hello", 0).test_unwrap();
        assert_eq!(env.label_str(), b"hello");
    }

    #[test]
    fn test_seal_empty_plaintext_fails() {
        let mut w = EnvelopeWriter::new(&key32());
        assert!(w.seal(b"", b"k", 0).is_err());
    }
}
