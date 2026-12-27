// kernel/src/fs/exofs/core/types.rs
//
// ═══════════════════════════════════════════════════════════════════════════════
// Fundamental ExoFS types — ObjectId, BlobId, EpochId, Extent, DiskOffset,
//   SnapshotId, TimeSpec, ByteRange, InlineData, PhysAddr
// Ring 0 · no_std · Exo-OS
// ═══════════════════════════════════════════════════════════════════════════════
//
// RULES:
//   • ONDISK-01 : on-disk structs -> #[repr(C)] + plain types
//   • LOBJ-05   : constant-time ObjectId comparison ct_eq()
//   • HASH-01   : BlobId = Blake3(raw UNCOMPRESSED content)
//   • ARITH-01  : checked_add/checked_mul for all disk offset calculations
//   • ARITH-02  : align_up never without checking overflow

use core::fmt;

// ─────────────────────────────────────────────────────────────────────────────
// ObjectId — stable identifier of a logical object
// ─────────────────────────────────────────────────────────────────────────────

/// Unique identifier of a LogicalObject (L-Obj).
///
/// Class 1: Blake3(blob_id || owner_cap) — computed ONCE ONLY, immutable.
/// Class 2: monotonic u64 counter — stable for life after creation.
#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(C)]
pub struct ObjectId(pub [u8; 32]);

impl ObjectId {
    /// Invalid identifier — corresponds to no object.
    pub const INVALID: Self = Self([0xFF; 32]);

    /// Returns a slice of the raw bytes.
    #[inline]
    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

impl Default for ObjectId {
    fn default() -> Self {
        Self::INVALID
    }
}

impl fmt::Display for ObjectId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for b in &self.0[..8] {
            write!(f, "{:02x}", b)?;
        }
        write!(f, "…")
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// BlobId — content-addressed identifier of a physical blob
// ─────────────────────────────────────────────────────────────────────────────

/// Identifier of a PhysicalBlob (P-Blob).
///
/// RULE HASH-01: BlobId = Blake3(data BEFORE compression and BEFORE
/// encryption). Never computed over compressed data.
#[derive(Copy, Clone, Debug, Eq, PartialOrd, Ord)]
#[repr(C)]
pub struct BlobId(pub [u8; 32]);

/// By words, without a call: tables of open files and sockets are searched for each read and write. The first word is
/// nearly always enough to tell two of them apart.
impl PartialEq for BlobId {
    #[inline(always)]
    fn eq(&self, other: &Self) -> bool {
        self.words().zip(other.words()).all(|(mine, its)| mine == its)
    }
}

impl core::hash::Hash for BlobId {
    fn hash<H: core::hash::Hasher>(&self, state: &mut H) {
        self.0.hash(state);
    }
}

impl BlobId {
    #[inline(always)]
    fn words(&self) -> impl Iterator<Item = u64> + '_ {
        self.0.as_chunks::<8>().0.iter().map(|word| u64::from_ne_bytes(*word))
    }

    pub const ZERO: Self = Self([0u8; 32]);

    #[inline]
    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    /// A number to spread them in lists: pipes and sockets only differ by a few bytes.
    pub fn spread(&self) -> u64 {
        let words = self.0.chunks_exact(8).map(|word| word.iter().fold(0, |word, &byte| word << 8 | u64::from(byte)));
        let hash = words.fold(0u64, |hash, word| (hash.rotate_left(23) ^ word).wrapping_mul(0x9E37_79B9_7F4A_7C15));
        hash ^ hash >> 32
    }

    /// True for kernel objects that only live in RAM (pipes, sockets, eventfd,
    /// epoll, memfd): `[tag, "EXO", sequence: u64, zeros]`.
    ///
    /// They use the blob cache as a buffer but are not files: they must never be
    /// saved to disk nor dropped from the cache under memory pressure.
    #[inline]
    pub fn is_volatile(&self) -> bool {
        self.0[1] == b'E'
            && self.0[2] == b'X'
            && self.0[3] == b'O'
            && self.0[12..].iter().all(|&b| b == 0)
    }
}

impl Default for BlobId {
    fn default() -> Self {
        Self::ZERO
    }
}

/// Derives the logical ObjectId used by ExoFS syscalls from a BlobId.
///
/// This transformation was historically duplicated across several handlers.
/// Centralizing it prevents `create/open/stat/path_resolve` from diverging on
/// the same logical identity.
pub fn object_id_from_blob_id(blob_id: &BlobId) -> ObjectId {
    let mut obj_bytes = [0u8; 32];
    let bid_bytes = blob_id.as_bytes();
    let mut i = 0usize;
    while i < 32 {
        obj_bytes[i] = bid_bytes[i] ^ 0x5A;
        i = i.wrapping_add(1);
    }
    ObjectId(obj_bytes)
}

// ─────────────────────────────────────────────────────────────────────────────
// EpochId — monotonic commit epoch counter
// ─────────────────────────────────────────────────────────────────────────────

/// Identifier of a commit Epoch.
///
/// Monotonically increasing. Value 0 is invalid (never committed).
#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(transparent)]
pub struct EpochId(pub u64);

impl Default for EpochId {
    fn default() -> Self {
        Self(0)
    }
}

impl EpochId {

    /// Returns the next epoch, saturating/failing at u64::MAX (explicit wrap-check).
    #[inline]
    pub fn next(self) -> Option<Self> {
        self.0.checked_add(1).map(Self)
    }
}

impl fmt::Display for EpochId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Epoch({})", self.0)
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// DiskOffset — 64-bit absolute disk address
// ─────────────────────────────────────────────────────────────────────────────

/// Absolute byte offset on the block device.
///
/// RULE ARITH-01: use checked_add() for ALL offset calculations.
#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(transparent)]
pub struct DiskOffset(pub u64);

impl DiskOffset {
    pub const ZERO: Self = Self(0);
}

impl fmt::Display for DiskOffset {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "DiskOff({:#x})", self.0)
    }
}
