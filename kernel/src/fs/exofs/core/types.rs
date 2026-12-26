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

    /// Constant-time comparison — resistance to timing attacks (rule LOBJ-05).
    #[inline]
    pub fn ct_eq(&self, other: &Self) -> bool {
        let mut acc: u8 = 0;
        for i in 0..32 {
            acc |= self.0[i] ^ other.0[i];
        }
        acc == 0
    }

    /// True if the identifier is manifestly invalid.
    #[inline]
    pub fn is_invalid(&self) -> bool {
        self.ct_eq(&Self::INVALID)
    }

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
    pub fn ct_eq(&self, other: &Self) -> bool {
        let mut acc: u8 = 0;
        for i in 0..32 {
            acc |= self.0[i] ^ other.0[i];
        }
        acc == 0
    }

    #[inline]
    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    /// True for kernel objects that only live in RAM (pipes, sockets, eventfd,
    /// epoll, memfd, inotify): `[tag, "EXO", sequence: u64, zeros]`.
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
    pub const INVALID: Self = Self(0);

    #[inline]
    pub fn is_valid(self) -> bool {
        self.0 != 0
    }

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
// SnapshotId
// ─────────────────────────────────────────────────────────────────────────────

/// Identifier of a snapshot (permanent epoch).
#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(transparent)]
pub struct SnapshotId(pub u64);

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
    pub const INVALID: Self = Self(u64::MAX);
    pub const ZERO: Self = Self(0);
    pub fn zero() -> Self {
        Self(0)
    }

    /// Safe addition: returns None on overflow (rule ARITH-01).
    #[inline]
    pub fn add(self, len: u64) -> Option<Self> {
        self.0.checked_add(len).map(Self)
    }

    /// 512-byte sector corresponding to this offset.
    #[inline]
    pub fn to_sector_512(self) -> u64 {
        self.0 / 512
    }

    /// 4096-byte sector corresponding to this offset.
    #[inline]
    pub fn to_sector_4k(self) -> u64 {
        self.0 / 4096
    }

    /// Rounds up to the nearest multiple of `align`.
    ///
    /// `align` must be a non-zero power of 2.
    /// Returns None on overflow (rule ARITH-02).
    #[inline]
    pub fn align_up(self, align: u64) -> Option<Self> {
        debug_assert!(
            align > 0 && align.is_power_of_two(),
            "align_up: non power-of-2"
        );
        let mask = align - 1;
        self.0.checked_add(mask).map(|v| Self(v & !mask))
    }

    /// Rounds down to the nearest multiple of `align`.
    ///
    /// `align` must be a non-zero power of 2.
    #[inline]
    pub fn align_down(self, align: u64) -> Self {
        debug_assert!(
            align > 0 && align.is_power_of_two(),
            "align_down: non power-of-2"
        );
        Self(self.0 & !(align - 1))
    }

    /// True if the offset is aligned to `align` bytes.
    #[inline]
    pub fn is_aligned(self, align: u64) -> bool {
        debug_assert!(align > 0 && align.is_power_of_two());
        self.0 & (align - 1) == 0
    }

    /// Signed byte distance between self and other (self - other).
    #[inline]
    pub fn distance(self, other: Self) -> Option<i64> {
        let a = self.0 as i128;
        let b = other.0 as i128;
        let d = a - b;
        if d < i64::MIN as i128 || d > i64::MAX as i128 {
            return None;
        }
        Some(d as i64)
    }

    /// True if this offset is the invalid sentinel offset.
    #[inline]
    pub fn is_invalid(self) -> bool {
        self == Self::INVALID
    }
}

impl fmt::Display for DiskOffset {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "DiskOff({:#x})", self.0)
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Extent — contiguous range of data on disk
// ─────────────────────────────────────────────────────────────────────────────

/// Contiguous range of physical data {offset, len}.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct Extent {
    /// Absolute offset of the start of the extent on disk.
    pub offset: DiskOffset,
    /// Length in bytes.
    pub len: u64,
}

impl Extent {
    pub const EMPTY: Self = Self {
        offset: DiskOffset(0),
        len: 0,
    };

    /// Creates an extent from an offset and a length.
    #[inline]
    pub const fn new(offset: u64, len: u64) -> Self {
        Self {
            offset: DiskOffset(offset),
            len,
        }
    }

    /// Returns the exclusive end offset. None on overflow.
    #[inline]
    pub fn end(self) -> Option<DiskOffset> {
        self.offset.add(self.len)
    }

    /// True if the extent is empty.
    #[inline]
    pub fn is_empty(self) -> bool {
        self.len == 0
    }

    /// True if `off` is inside this extent.
    #[inline]
    pub fn contains_offset(self, off: DiskOffset) -> bool {
        off.0 >= self.offset.0 && self.end().map(|e| off.0 < e.0).unwrap_or(false)
    }

    /// True if the two extents overlap (non-empty intersection).
    pub fn overlaps(self, other: Extent) -> bool {
        let a_end = match self.end() {
            Some(v) => v.0,
            None => return false,
        };
        let b_end = match other.end() {
            Some(v) => v.0,
            None => return false,
        };
        self.offset.0 < b_end && other.offset.0 < a_end
    }

    /// Computes the intersection of two extents.
    ///
    /// Returns None if the intersection is empty or on overflow.
    pub fn intersection(self, other: Extent) -> Option<Extent> {
        let start = self.offset.0.max(other.offset.0);
        let a_end = self.end()?.0;
        let b_end = other.end()?.0;
        let end = a_end.min(b_end);
        if start >= end {
            return None;
        }
        Some(Extent {
            offset: DiskOffset(start),
            len: end - start,
        })
    }

    /// Merges two contiguous or adjacent extents into one.
    ///
    /// Returns None if the extents are not contiguous or on overflow.
    pub fn merge(self, other: Extent) -> Option<Extent> {
        let a_end = self.end()?.0;
        let b_end = other.end()?.0;
        if a_end == other.offset.0 {
            // self is before other
            Some(Extent {
                offset: self.offset,
                len: self.len.checked_add(other.len)?,
            })
        } else if b_end == self.offset.0 {
            // other is before self
            Some(Extent {
                offset: other.offset,
                len: other.len.checked_add(self.len)?,
            })
        } else {
            None
        }
    }

    /// Splits the extent at offset `split_at` (relative to the start of the extent).
    ///
    /// Returns (left, right). Returns None if `split_at` is out of bounds.
    pub fn split(self, split_at: u64) -> Option<(Extent, Extent)> {
        if split_at == 0 || split_at >= self.len {
            return None;
        }
        let left = Extent {
            offset: self.offset,
            len: split_at,
        };
        let right = Extent {
            offset: DiskOffset(self.offset.0.checked_add(split_at)?),
            len: self.len - split_at,
        };
        Some((left, right))
    }

    /// Aligns this extent down to `block_size` for the offset,
    /// and up for the end (conservative rounding).
    pub fn expand_to_block_boundaries(self, block_size: u64) -> Option<Extent> {
        let aligned_start = self.offset.align_down(block_size);
        let raw_end = self.end()?.0;
        let aligned_end = DiskOffset(raw_end).align_up(block_size)?.0;
        let new_len = aligned_end.checked_sub(aligned_start.0)?;
        Some(Extent {
            offset: aligned_start,
            len: new_len,
        })
    }
}

impl fmt::Display for Extent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Ext({:#x}+{:#x})", self.offset.0, self.len)
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// PhysAddr — kernel page physical address
// ─────────────────────────────────────────────────────────────────────────────

/// Physical RAM address (for DMA/frame allocation).
#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(transparent)]
pub struct PhysAddr(pub u64);

impl PhysAddr {
    /// Aligns down.
    #[inline]
    pub fn align_down(self, align: u64) -> Self {
        debug_assert!(align > 0 && align.is_power_of_two());
        Self(self.0 & !(align - 1))
    }

    /// Aligns up (None on overflow).
    #[inline]
    pub fn align_up(self, align: u64) -> Option<Self> {
        debug_assert!(align > 0 && align.is_power_of_two());
        self.0
            .checked_add(align - 1)
            .map(|v| Self(v & !(align - 1)))
    }
}

impl fmt::Display for PhysAddr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Phys({:#x})", self.0)
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// TimeSpec — kernel timestamping (monotonic ticks, no_std)
// ─────────────────────────────────────────────────────────────────────────────

/// Timestamp based on system timer ticks.
///
/// Not tied to wall-clock time (no timezone, no NTP).
/// Used for last_modified, last_accessed in metadata.
#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
#[repr(C)]
pub struct TimeSpec {
    /// Seconds since boot (or arbitrary epoch).
    pub secs: u64,
    /// Nanoseconds [0, 999_999_999].
    pub nanos: u32,
    /// Padding for 16B alignment.
    _pad: u32,
}

impl TimeSpec {
    /// Zero timestamp (origin / invalid value).
    pub const ZERO: Self = Self {
        secs: 0,
        nanos: 0,
        _pad: 0,
    };

    /// Creates a TimeSpec from seconds and nanoseconds.
    ///
    /// Normalizes nanos >= 1_000_000_000.
    pub fn new(secs: u64, nanos: u32) -> Self {
        let extra_secs = (nanos / 1_000_000_000) as u64;
        let norm_nanos = nanos % 1_000_000_000;
        Self {
            secs: secs.saturating_add(extra_secs),
            nanos: norm_nanos,
            _pad: 0,
        }
    }

    /// Creates from milliseconds since origin.
    pub fn from_millis(ms: u64) -> Self {
        Self::new(ms / 1_000, ((ms % 1_000) * 1_000_000) as u32)
    }

    /// Duration in milliseconds (precision loss below 1 ms).
    pub fn as_millis(self) -> u64 {
        self.secs
            .saturating_mul(1_000)
            .saturating_add((self.nanos / 1_000_000) as u64)
    }

    /// Saturating subtraction: returns duration between two timestamps.
    pub fn saturating_elapsed(self, older: TimeSpec) -> TimeSpec {
        if self <= older {
            return Self::ZERO;
        }
        let (mut s, mut n) = (self.secs - older.secs, self.nanos);
        if n < older.nanos {
            s = s.saturating_sub(1);
            n = n + 1_000_000_000 - older.nanos;
        } else {
            n -= older.nanos;
        }
        Self {
            secs: s,
            nanos: n,
            _pad: 0,
        }
    }

    /// True if this timestamp is newer than `other`.
    #[inline]
    pub fn is_after(self, other: TimeSpec) -> bool {
        self > other
    }
}

impl fmt::Display for TimeSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{:09}s", self.secs, self.nanos)
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// ByteRange — logical byte range in an object (user view)
// ─────────────────────────────────────────────────────────────────────────────

/// Logical byte range {start, len} within an object (not on disk).
///
/// Unlike `Extent`, carries no physical address.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct ByteRange {
    pub start: u64,
    pub len: u64,
}

impl ByteRange {
    pub const EMPTY: Self = Self { start: 0, len: 0 };

    /// Creates a ByteRange.
    #[inline]
    pub const fn new(start: u64, len: u64) -> Self {
        Self { start, len }
    }

    /// Returns the exclusive end position. None on overflow.
    #[inline]
    pub fn end(self) -> Option<u64> {
        self.start.checked_add(self.len)
    }

    /// True if the range is empty.
    #[inline]
    pub fn is_empty(self) -> bool {
        self.len == 0
    }

    /// True if `offset` is inside the range.
    #[inline]
    pub fn contains(self, offset: u64) -> bool {
        offset >= self.start && self.end().map(|e| offset < e).unwrap_or(false)
    }

    /// Intersection of two ByteRanges.
    pub fn intersection(self, other: ByteRange) -> Option<ByteRange> {
        let start = self.start.max(other.start);
        let end = self.end()?.min(other.end()?);
        if start >= end {
            return None;
        }
        Some(ByteRange {
            start,
            len: end - start,
        })
    }

    /// True if the two ranges overlap.
    pub fn overlaps(self, other: ByteRange) -> bool {
        self.intersection(other).is_some()
    }

    /// Splits the range at relative offset `split_at`.
    pub fn split(self, split_at: u64) -> Option<(ByteRange, ByteRange)> {
        if split_at == 0 || split_at >= self.len {
            return None;
        }
        let left = ByteRange {
            start: self.start,
            len: split_at,
        };
        let right = ByteRange {
            start: self.start.checked_add(split_at)?,
            len: self.len - split_at,
        };
        Some((left, right))
    }
}

impl fmt::Display for ByteRange {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "ByteRange({:#x}..{:#x})",
            self.start,
            self.end().unwrap_or(u64::MAX)
        )
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// InlineData — inline data (small objects <= INLINE_DATA_MAX_SIZE)
// ─────────────────────────────────────────────────────────────────────────────

/// Inline data buffer for small objects (<= 128 bytes).
///
/// Avoids allocating a disk extent for small blobs (configs, keys).
/// Maximum size defined by `INLINE_DATA_MAX_SIZE` in constants.rs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InlineData {
    buf: [u8; 128],
    len: usize,
}

impl InlineData {
    /// Empty buffer.
    pub const EMPTY: Self = Self {
        buf: [0u8; 128],
        len: 0,
    };

    /// Creates from a slice. Returns None if len > 128.
    pub fn from_slice(data: &[u8]) -> Option<Self> {
        if data.len() > 128 {
            return None;
        }
        let mut s = Self::EMPTY;
        s.buf[..data.len()].copy_from_slice(data);
        s.len = data.len();
        Some(s)
    }

    /// Returns the data.
    #[inline]
    pub fn as_slice(&self) -> &[u8] {
        &self.buf[..self.len]
    }

    /// Data length.
    #[inline]
    pub fn len(&self) -> usize {
        self.len
    }

    /// True if empty.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}

impl Default for InlineData {
    fn default() -> Self {
        Self::EMPTY
    }
}
