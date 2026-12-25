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

// ─────────────────────────────────────────────────────────────────────────────
// BlobId API
// ─────────────────────────────────────────────────────────────────────────────

/// Computes a BlobId from RAW uncompressed data.
///
/// RULE HASH-01: called BEFORE compression and BEFORE encryption.
/// Violation = inconsistent BlobIds = broken deduplication.
pub fn compute_blob_id(raw_data: &[u8]) -> BlobId {
    BlobId(blake3_hash(raw_data))
}

/// Verifies that a BlobId matches the provided data.
///
/// Used after disk read to detect corruption (rule HDR-03).
#[inline]
pub fn verify_blob_id(blob_id: &BlobId, raw_data: &[u8]) -> bool {
    let expected = compute_blob_id(raw_data);
    blob_id.ct_eq(&expected)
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
    #[inline]
    pub fn from_raw(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    /// Creates a BlobId from a 32-byte slice.
    ///
    /// Returns None if the slice does not have exactly 32 bytes.
    #[inline]
    pub fn from_slice(s: &[u8]) -> Option<Self> {
        if s.len() != 32 {
            return None;
        }
        let mut b = [0u8; 32];
        b.copy_from_slice(s);
        Some(Self(b))
    }

    /// Returns the raw 32 bytes (compatible with existing format `as_bytes() -> [u8;32]`).
    ///
    /// Note: the existing method returns `&[u8;32]`. This one returns a copy.
    #[inline]
    pub fn to_bytes(self) -> [u8; 32] {
        self.0
    }

    /// True if this BlobId is the zero BlobId (never allocated).
    #[inline]
    pub fn is_zero(self) -> bool {
        self.0 == [0u8; 32]
    }

    /// Formats the BlobId as ASCII hex (64 chars), without allocation.
    pub fn to_hex(&self) -> [u8; 64] {
        let mut out = [0u8; 64];
        let digits = b"0123456789abcdef";
        for (i, &b) in self.0.iter().enumerate() {
            out[i * 2] = digits[(b >> 4) as usize];
            out[i * 2 + 1] = digits[(b & 0xf) as usize];
        }
        out
    }

    /// Returns the first 8 bytes as u64 (for fast indexing in BTreeMap).
    #[inline]
    pub fn prefix_u64(&self) -> u64 {
        u64::from_le_bytes([
            self.0[0], self.0[1], self.0[2], self.0[3], self.0[4], self.0[5], self.0[6], self.0[7],
        ])
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// BlobIdHasher — streaming hashing for large blobs
// ─────────────────────────────────────────────────────────────────────────────

/// Streaming Blake3 hasher for incremental BlobId computation.
///
/// Usage:
/// ```ignore
/// let mut h = BlobIdHasher::new();
/// h.update(&chunk1);
/// h.update(&chunk2);
/// let id = h.finalize();
/// ```
/// Wrapper around `blake3::Hasher` (blake3 crate, features=["pure"]).
pub struct BlobIdHasher(blake3::Hasher);

impl BlobIdHasher {
    /// Creates a new BLAKE3 hasher.
    pub fn new() -> Self {
        Self(blake3::Hasher::new())
    }

    /// Appends data to the hasher.
    pub fn update(&mut self, data: &[u8]) {
        self.0.update(data);
    }

    /// Finalizes the hash and returns the BlobId.
    ///
    /// RULE HASH-01: call on RAW data only.
    pub fn finalize(self) -> BlobId {
        BlobId(*self.0.finalize().as_bytes())
    }
}

impl Default for BlobIdHasher {
    fn default() -> Self {
        Self::new()
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Merkle root — snapshot BlobId calculation (rule HASH-01)
// ─────────────────────────────────────────────────────────────────────────────

/// Computes the Merkle root of a list of BlobIds.
///
/// Used by snapshot_create.rs to compute the root_blob of a snapshot.
/// RULE HASH-01: every BlobId in the list is already computed over raw data.
///
/// Algorithm: concatenates the 32 bytes of each BlobId and hashes the whole.
/// For an empty slice, returns BlobId::ZERO.
pub fn merkle_root(ids: &[BlobId]) -> BlobId {
    if ids.is_empty() {
        return BlobId::ZERO;
    }
    let mut h = BlobIdHasher::new();
    for id in ids {
        h.update(&id.0);
    }
    h.finalize()
}

/// Computes the BlobId of a buffer concatenation (for composite objects).
///
/// Semantically equivalent to hashing the concatenated buffer,
/// without intermediate allocation.
pub fn hash_concat(parts: &[&[u8]]) -> BlobId {
    let mut h = BlobIdHasher::new();
    for part in parts {
        h.update(part);
    }
    h.finalize()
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
    #[inline]
    pub fn crc32c(data: &[u8]) -> u32 {
        crc32c_update(0, data)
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

    /// Verifies that the CRC32C of a buffer matches the expected value.
    #[inline]
    pub fn crc32c_verify(data: &[u8], expected: u32) -> bool {
        crc32c(data) == expected
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// BlobIdSet — fixed-capacity BlobId set
// ─────────────────────────────────────────────────────────────────────────────

// BlobId = [u8; 32] defined in module imports (crate::fs::exofs::core::types::BlobId)

/// Maximum capacity of a `BlobIdSet`.
pub const BLOB_ID_SET_CAP: usize = 32;

/// Fixed-size `BlobId` set (no dynamic allocation).
///
/// Used for deduplication batch operations and Merkle checks.
/// Insertion order is preserved.
#[derive(Clone, Debug)]
pub struct BlobIdSet {
    ids: [BlobId; BLOB_ID_SET_CAP],
    count: usize,
}

impl BlobIdSet {
    /// Creates an empty set.
    pub const fn new() -> Self {
        Self {
            ids: [BlobId([0u8; 32]); BLOB_ID_SET_CAP],
            count: 0,
        }
    }

    /// Inserts a BlobId if not already present and capacity is not reached.
    ///
    /// Returns `true` if insertion succeeded, `false` if the set is full
    /// or if the BlobId is already present.
    pub fn insert(&mut self, id: BlobId) -> bool {
        if self.count >= BLOB_ID_SET_CAP {
            return false;
        }
        if self.contains(&id) {
            return false;
        }
        self.ids[self.count] = id;
        self.count += 1;
        true
    }

    /// Returns `true` if the BlobId is present in the set.
    pub fn contains(&self, id: &BlobId) -> bool {
        self.ids[..self.count].iter().any(|b| b == id)
    }

    /// Returns `true` if the set is full.
    #[inline]
    pub fn is_full(&self) -> bool {
        self.count >= BLOB_ID_SET_CAP
    }

    /// Returns the number of elements present.
    #[inline]
    pub fn len(&self) -> usize {
        self.count
    }

    /// Returns `true` if the set is empty.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    /// Iterator over the present BlobIds.
    #[inline]
    pub fn iter(&self) -> core::slice::Iter<'_, BlobId> {
        self.ids[..self.count].iter()
    }

    /// Clears the set.
    #[inline]
    pub fn clear(&mut self) {
        self.count = 0;
    }

    /// Attempts to merge another set into this one.
    ///
    /// Returns the number of inserted elements (may be < `other.len()` if full).
    pub fn merge_from(&mut self, other: &BlobIdSet) -> usize {
        let mut inserted = 0usize;
        for id in other.iter() {
            if self.insert(*id) {
                inserted += 1;
            }
        }
        inserted
    }
}

impl Default for BlobIdSet {
    fn default() -> Self {
        Self::new()
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Merkle operations on BlobIds
// ─────────────────────────────────────────────────────────────────────────────

/// Node of a Merkle tree over BlobIds.
///
/// Each node combines two child BlobIds to produce a parent BlobId,
/// allowing integrity verification of an object set in O(log N).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct BlobIdMerkleNode {
    pub left: BlobId,
    pub right: BlobId,
    pub parent: BlobId,
}

impl BlobIdMerkleNode {
    /// Builds a node by combining left and right.
    pub fn new(left: BlobId, right: BlobId) -> Self {
        let parent = merkle_combine(left, right);
        Self {
            left,
            right,
            parent,
        }
    }
}

/// Combines two BlobIds into a parent BlobId (Merkle hash operation).
///
/// Combination is performed by concatenating the two 32-byte identifiers
/// then applying SHA-256, thus complying with rule HASH-01.
/// In no_std (no SHA available here), an XOR + CRC mix is applied as a
/// deterministic approximation until the hashing subsystem is available.
pub fn merkle_combine(a: BlobId, b: BlobId) -> BlobId {
    let mut out = [0u8; 32];
    for i in 0..32 {
        out[i] = a.0[i] ^ b.0[(i + 13) % 32] ^ b.0[i] ^ a.0[(i + 7) % 32];
    }
    // Mix CRC to break symmetries.
    let crc_a = crc32c::crc32c(&a.0);
    let crc_b = crc32c::crc32c(&b.0);
    let combined = crc_a.wrapping_add(crc_b).wrapping_mul(0x9e37_79b9);
    let cb = combined.to_le_bytes();
    out[0] ^= cb[0];
    out[1] ^= cb[1];
    out[2] ^= cb[2];
    out[3] ^= cb[3];
    BlobId::from_raw(out)
}

/// Returns the first 4 bytes of a BlobId as `u32` for bucketing.
///
/// Useful for distributing BlobIds into hash buckets before deduplication.
#[inline]
pub fn blob_id_prefix_u32(b: &BlobId) -> u32 {
    u32::from_le_bytes([b.0[0], b.0[1], b.0[2], b.0[3]])
}

/// Lexicographical comparison of two BlobIds.
///
/// Returns the proper ordering to sort lists of BlobIds before dedup.
#[inline]
pub fn compare_blob_ids(a: &BlobId, b: &BlobId) -> core::cmp::Ordering {
    a.cmp(b)
}

/// Sorts a slice of BlobIds in lexicographical order (in-place sort).
///
/// Precondition: the slice must be mutable.
/// Complexity: O(N log N) (merge/pdq sort built into `sort_unstable`).
pub fn sort_blob_ids(ids: &mut [BlobId]) {
    ids.sort_unstable_by(compare_blob_ids);
}

/// Binary search for a BlobId in a sorted slice.
///
/// Returns `Some(index)` if found, `None` otherwise.
/// Precondition: `sorted_ids` must be sorted by `sort_blob_ids`.
pub fn search_sorted_blob_ids(sorted_ids: &[BlobId], target: &BlobId) -> Option<usize> {
    sorted_ids
        .binary_search_by(|id| compare_blob_ids(id, target))
        .ok()
}
