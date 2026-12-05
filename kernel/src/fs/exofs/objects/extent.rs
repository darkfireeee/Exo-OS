// SPDX-License-Identifier: GPL-3.0
// ExoFS — extent.rs
// Contiguous disk data range (Extent).
// Rules:
//   ONDISK-01 : ObjectExtentDisk → #[repr(C, packed)], plain types only
//   ARITH-02  : checked_add / saturating_* for all offset arithmetic
//   NO-STD-01 : core::fmt for Display/Debug

use crate::fs::exofs::core::{DiskOffset, ExofsError, ExofsResult, Extent};
use core::cmp::Ordering;
use core::fmt;
use core::mem;

// ── Constants ──────────────────────────────────────────────────────────────────

/// On-disk size of an `ObjectExtentDisk` (32 bytes, ONDISK-01).
pub const EXTENT_DISK_SIZE: usize = mem::size_of::<ObjectExtentDisk>();

/// Maximum size of a single extent (16 GiB, safety limit).
pub const EXTENT_MAX_LEN: u64 = 16 * 1024 * 1024 * 1024;

/// Invalid logical offset (sentinel).
pub const EXTENT_INVALID_OFFSET: u64 = u64::MAX;

// ── Extent flags ───────────────────────────────────────────────────────────────

/// Bit 0: sparse extent (file hole, unpersisted zeros).
pub const EXTENT_FLAG_SPARSE: u8 = 1 << 0;
/// Bit 1: compressed data on disk.
pub const EXTENT_FLAG_COMPRESSED: u8 = 1 << 1;
/// Bit 2: Copy-on-Write extent (shared across snapshots).
pub const EXTENT_FLAG_COW: u8 = 1 << 2;
/// Bit 3: extent currently being written (dirty, not yet committed).
pub const EXTENT_FLAG_DIRTY: u8 = 1 << 3;
/// Bit 4: encrypted data.
pub const EXTENT_FLAG_ENCRYPTED: u8 = 1 << 4;

// ── On-disk representation ─────────────────────────────────────────────────────

/// Entry for an extent in an object's extent tree (on-disk).
///
/// Rule ONDISK-01: `#[repr(C, packed)]`, plain types only.
/// Fixed size: 32 bytes.
///
/// Layout:
/// ```text
///  0.. 7  logical_offset  u64
///  8..15  disk_offset     u64
/// 16..23  len             u64
/// 24      flags           u8
/// 25..31  _pad            [u8;7]
/// ```
#[repr(C, packed)]
#[derive(Copy, Clone)]
pub struct ObjectExtentDisk {
    /// Logical offset within the object (in bytes).
    pub logical_offset: u64,
    /// Disk offset of the first data byte.
    pub disk_offset: u64,
    /// Extent length in bytes.
    pub len: u64,
    /// Flags (EXTENT_FLAG_*).
    pub flags: u8,
    /// Padding to align to 32 bytes.
    pub _pad: [u8; 7],
}

// Compile-time size check.
const _: () = assert!(
    mem::size_of::<ObjectExtentDisk>() == 32,
    "ObjectExtentDisk doit être exactement 32 octets (ONDISK-01)"
);

impl ObjectExtentDisk {
    // Flag constants (aliases for compatibility).
    pub const FLAG_SPARSE: u8 = EXTENT_FLAG_SPARSE;
    pub const FLAG_COMPRESSED: u8 = EXTENT_FLAG_COMPRESSED;
    pub const FLAG_COW: u8 = EXTENT_FLAG_COW;
    pub const FLAG_DIRTY: u8 = EXTENT_FLAG_DIRTY;
    pub const FLAG_ENCRYPTED: u8 = EXTENT_FLAG_ENCRYPTED;

    /// Creates a new on-disk extent.
    pub fn new(logical_offset: u64, disk_offset: u64, len: u64, flags: u8) -> Self {
        Self {
            logical_offset,
            disk_offset,
            len,
            flags,
            _pad: [0u8; 7],
        }
    }

    /// Returns `true` if the extent is sparse (file hole).
    #[inline]
    pub fn is_sparse(self) -> bool {
        self.flags & Self::FLAG_SPARSE != 0
    }

    /// Returns `true` if the extent is compressed.
    #[inline]
    pub fn is_compressed(self) -> bool {
        self.flags & Self::FLAG_COMPRESSED != 0
    }

    /// Returns `true` if the extent is Copy-on-Write.
    #[inline]
    pub fn is_cow(self) -> bool {
        self.flags & Self::FLAG_COW != 0
    }

    /// Computes the exclusive logical end offset of the extent.
    ///
    /// Rule ARITH-02: `checked_add`.
    pub fn logical_end(self) -> ExofsResult<u64> {
        let lo = { self.logical_offset };
        let len = { self.len };
        lo.checked_add(len).ok_or(ExofsError::Overflow)
    }

    /// Computes the exclusive disk end offset.
    pub fn disk_end(self) -> ExofsResult<u64> {
        let do_ = { self.disk_offset };
        let len = { self.len };
        do_.checked_add(len).ok_or(ExofsError::Overflow)
    }

    /// Validates extent consistency.
    ///
    /// Checks:
    /// 1. `len > 0` (a zero-length extent is invalid)
    /// 2. `len ≤ EXTENT_MAX_LEN`
    /// 3. No overflow on `logical_offset + len`
    /// 4. No overflow on `disk_offset + len`
    pub fn validate(self) -> ExofsResult<()> {
        let len = { self.len };
        if len == 0 {
            return Err(ExofsError::InvalidArgument);
        }
        if len > EXTENT_MAX_LEN {
            return Err(ExofsError::InvalidArgument);
        }
        self.logical_end()?;
        if !self.is_sparse() {
            self.disk_end()?;
        }
        Ok(())
    }
}

impl fmt::Debug for ObjectExtentDisk {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "ObjectExtentDisk {{ lo: {:#x}, do: {:#x}, len: {}, flags: {:#x} }}",
            { self.logical_offset },
            { self.disk_offset },
            { self.len },
            self.flags,
        )
    }
}

// ── In-memory ObjectExtent ─────────────────────────────────────────────────────

/// In-memory object extent.
///
/// Combines the logical offset within the object and the corresponding physical
/// disk range. Used in `ExtentTree` for L-Obj → disk mapping.
#[derive(Copy, Clone, Debug)]
pub struct ObjectExtent {
    /// Logical offset within the object (in bytes).
    pub logical_offset: u64,
    /// Physical disk range (offset + length).
    pub physical: Extent,
    /// Flags (EXTENT_FLAG_*).
    pub flags: u8,
}

impl ObjectExtent {
    // ── Constructors ─────────────────────────────────────────────────────────

    /// Creates an in-memory extent.
    pub fn new(logical_offset: u64, disk_offset: DiskOffset, len: u64, flags: u8) -> Self {
        Self {
            logical_offset,
            physical: Extent {
                offset: disk_offset,
                len,
            },
            flags,
        }
    }

    /// Constructs from the on-disk representation.
    pub fn from_disk(d: ObjectExtentDisk) -> Self {
        Self {
            logical_offset: d.logical_offset,
            physical: Extent {
                offset: DiskOffset(d.disk_offset),
                len: d.len,
            },
            flags: d.flags,
        }
    }

    /// Serializes to the on-disk representation.
    pub fn to_disk(&self) -> ObjectExtentDisk {
        ObjectExtentDisk {
            logical_offset: self.logical_offset,
            disk_offset: self.physical.offset.0,
            len: self.physical.len,
            flags: self.flags,
            _pad: [0u8; 7],
        }
    }

    // ── Accessors ─────────────────────────────────────────────────────────────

    /// Extent length in bytes.
    #[inline]
    pub fn len(&self) -> u64 {
        self.physical.len
    }

    /// Exclusive logical end offset.
    #[inline]
    pub fn logical_end(&self) -> ExofsResult<u64> {
        self.logical_offset
            .checked_add(self.physical.len)
            .ok_or(ExofsError::Overflow)
    }

    /// Exclusive disk end offset.
    #[inline]
    pub fn disk_end(&self) -> ExofsResult<u64> {
        self.physical
            .offset
            .0
            .checked_add(self.physical.len)
            .ok_or(ExofsError::Overflow)
    }

    // ── Flags ─────────────────────────────────────────────────────────────────

    #[inline]
    pub fn is_sparse(&self) -> bool {
        self.flags & EXTENT_FLAG_SPARSE != 0
    }
    #[inline]
    pub fn is_compressed(&self) -> bool {
        self.flags & EXTENT_FLAG_COMPRESSED != 0
    }
    #[inline]
    pub fn is_cow(&self) -> bool {
        self.flags & EXTENT_FLAG_COW != 0
    }
    #[inline]
    pub fn is_dirty(&self) -> bool {
        self.flags & EXTENT_FLAG_DIRTY != 0
    }
    #[inline]
    pub fn is_encrypted(&self) -> bool {
        self.flags & EXTENT_FLAG_ENCRYPTED != 0
    }

    /// Sets the dirty flag (extent modified in memory).
    #[inline]
    pub fn mark_dirty(&mut self) {
        self.flags |= EXTENT_FLAG_DIRTY;
    }

    /// Clears the dirty flag (extent committed to disk).
    #[inline]
    pub fn clear_dirty(&mut self) {
        self.flags &= !EXTENT_FLAG_DIRTY;
    }

    /// Marks the extent as Copy-on-Write.
    #[inline]
    pub fn mark_cow(&mut self) {
        self.flags |= EXTENT_FLAG_COW;
    }

    // ── Geometry ──────────────────────────────────────────────────────────────

    /// Returns `true` if logical offset `offset` falls within this extent.
    #[inline]
    pub fn contains_offset(&self, offset: u64) -> bool {
        if offset < self.logical_offset {
            return false;
        }
        match self.logical_end() {
            Ok(end) => offset < end,
            Err(_) => false,
        }
    }

    /// Returns `true` if this extent overlaps `other` in logical space.
    pub fn overlaps_logical(&self, other: &ObjectExtent) -> bool {
        let self_end = match self.logical_end() {
            Ok(e) => e,
            Err(_) => return false,
        };
        let other_end = match other.logical_end() {
            Ok(e) => e,
            Err(_) => return false,
        };
        self.logical_offset < other_end && other.logical_offset < self_end
    }

    /// Returns `true` if this extent is adjacent (immediately after) to `prev`.
    ///
    /// Both logical AND physical adjacency (disk blocks are contiguous).
    pub fn is_contiguous_with(&self, prev: &ObjectExtent) -> bool {
        match (prev.logical_end(), prev.disk_end()) {
            (Ok(log_end), Ok(disk_end)) => {
                log_end == self.logical_offset
                    && disk_end == self.physical.offset.0
                    && self.flags == prev.flags
            }
            _ => false,
        }
    }

    /// Attempts to merge `other` into `self` if both are contiguous.
    ///
    /// Returns `Ok(())` if the merge succeeded, `Err` otherwise.
    pub fn try_merge(&mut self, other: &ObjectExtent) -> ExofsResult<()> {
        if !other.is_contiguous_with(self) {
            return Err(ExofsError::InvalidArgument);
        }
        // ARITH-02: saturating_add — validation will be re-run by the caller.
        self.physical.len = self
            .physical
            .len
            .checked_add(other.physical.len)
            .ok_or(ExofsError::Overflow)?;
        Ok(())
    }

    /// Splits the extent into [self, right] at logical offset `split_offset`.
    ///
    /// After the call, `self` covers `[logical_offset, split_offset)` and
    /// the returned value covers `[split_offset, old_end)`.
    ///
    /// Returns `Err` if `split_offset` is not strictly inside the extent.
    pub fn split_at(&self, split_offset: u64) -> ExofsResult<(ObjectExtent, ObjectExtent)> {
        if split_offset <= self.logical_offset {
            return Err(ExofsError::InvalidArgument);
        }
        let end = self.logical_end()?;
        if split_offset >= end {
            return Err(ExofsError::InvalidArgument);
        }
        // ARITH-02 calculation.
        let left_len = split_offset
            .checked_sub(self.logical_offset)
            .ok_or(ExofsError::Overflow)?;
        let right_len = end.checked_sub(split_offset).ok_or(ExofsError::Overflow)?;
        let right_disk_offset = self
            .physical
            .offset
            .0
            .checked_add(left_len)
            .ok_or(ExofsError::Overflow)?;

        let left = ObjectExtent::new(
            self.logical_offset,
            self.physical.offset,
            left_len,
            self.flags,
        );
        let right = ObjectExtent::new(
            split_offset,
            DiskOffset(right_disk_offset),
            right_len,
            self.flags,
        );
        Ok((left, right))
    }

    /// Creates a CoW copy of this extent at a new `disk_offset`.
    ///
    /// The new extent inherits all flags except `DIRTY`, and receives `COW`.
    pub fn cow_copy(&self, new_disk_offset: DiskOffset) -> ObjectExtent {
        let mut flags = self.flags;
        flags &= !EXTENT_FLAG_DIRTY;
        flags |= EXTENT_FLAG_COW;
        ObjectExtent {
            logical_offset: self.logical_offset,
            physical: Extent {
                offset: new_disk_offset,
                len: self.physical.len,
            },
            flags,
        }
    }

    // ── Validation ────────────────────────────────────────────────────────────

    /// Validates the in-memory consistency of this extent.
    pub fn validate(&self) -> ExofsResult<()> {
        if self.physical.len == 0 {
            return Err(ExofsError::InvalidArgument);
        }
        if self.physical.len > EXTENT_MAX_LEN {
            return Err(ExofsError::InvalidArgument);
        }
        self.logical_end()?;
        if !self.is_sparse() {
            self.disk_end()?;
        }
        Ok(())
    }
}

// ── Ordering ───────────────────────────────────────────────────────────────────

impl PartialEq for ObjectExtent {
    fn eq(&self, other: &Self) -> bool {
        self.logical_offset == other.logical_offset
    }
}

impl Eq for ObjectExtent {}

impl PartialOrd for ObjectExtent {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for ObjectExtent {
    fn cmp(&self, other: &Self) -> Ordering {
        self.logical_offset.cmp(&other.logical_offset)
    }
}

// ── Display ────────────────────────────────────────────────────────────────────

impl fmt::Display for ObjectExtent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "Extent[lo={:#x}, do={:#x}, len={}, flags={}{}{}{} ]",
            self.logical_offset,
            self.physical.offset.0,
            self.physical.len,
            if self.is_sparse() { "S" } else { "-" },
            if self.is_compressed() { "C" } else { "-" },
            if self.is_cow() { "W" } else { "-" },
            if self.is_dirty() { "D" } else { "-" },
        )
    }
}

// ── ExtentStats ────────────────────────────────────────────────────────────────

/// Statistics for extent operations.
#[derive(Default, Debug, Clone)]
pub struct ExtentStats {
    /// Number of extents created.
    pub created: u64,
    /// Number of extents merged.
    pub merged: u64,
    /// Number of extents split.
    pub split: u64,
    /// Number of CoW copies.
    pub cow_copies: u64,
    /// Number of validation errors.
    pub validate_errors: u64,
}

impl ExtentStats {
    pub const fn new() -> Self {
        Self {
            created: 0,
            merged: 0,
            split: 0,
            cow_copies: 0,
            validate_errors: 0,
        }
    }
}

impl fmt::Display for ExtentStats {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "ExtentStats {{ created: {}, merged: {}, split: {}, \
             cow: {}, validate_err: {} }}",
            self.created, self.merged, self.split, self.cow_copies, self.validate_errors,
        )
    }
}

// ── ExtentBuilder ──────────────────────────────────────────────────────────────

/// Fluent builder for creating an `ObjectExtent`.
#[derive(Default)]
pub struct ExtentBuilder {
    logical_offset: u64,
    disk_offset: u64,
    len: u64,
    flags: u8,
}

impl ExtentBuilder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn logical_offset(mut self, v: u64) -> Self {
        self.logical_offset = v;
        self
    }

    pub fn disk_offset(mut self, v: u64) -> Self {
        self.disk_offset = v;
        self
    }

    pub fn len(mut self, v: u64) -> Self {
        self.len = v;
        self
    }

    pub fn sparse(mut self) -> Self {
        self.flags |= EXTENT_FLAG_SPARSE;
        self
    }

    pub fn compressed(mut self) -> Self {
        self.flags |= EXTENT_FLAG_COMPRESSED;
        self
    }

    pub fn cow(mut self) -> Self {
        self.flags |= EXTENT_FLAG_COW;
        self
    }

    /// Builds the `ObjectExtent` after validation.
    pub fn build(self) -> ExofsResult<ObjectExtent> {
        let ext = ObjectExtent::new(
            self.logical_offset,
            DiskOffset(self.disk_offset),
            self.len,
            self.flags,
        );
        ext.validate()?;
        Ok(ext)
    }
}

// ── Tests ──────────────────────────────────────────────────────────────────────

#[cfg(test)]
use crate::fs::exofs::test_support::TestUnwrapExt;
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_extent_disk_size() {
        assert_eq!(mem::size_of::<ObjectExtentDisk>(), 32);
    }

    #[test]
    fn test_from_disk_roundtrip() {
        let d = ObjectExtentDisk::new(0x1000, 0x4000, 0x2000, EXTENT_FLAG_SPARSE);
        let e = ObjectExtent::from_disk(d);
        let d2 = e.to_disk();
        assert_eq!({ d.logical_offset }, { d2.logical_offset });
        assert_eq!({ d.len }, { d2.len });
    }

    #[test]
    fn test_contains_offset() {
        let e = ObjectExtent::new(0x1000, DiskOffset(0x4000), 0x1000, 0);
        assert!(e.contains_offset(0x1000));
        assert!(e.contains_offset(0x1FFF));
        assert!(!e.contains_offset(0x2000));
        assert!(!e.contains_offset(0x0FFF));
    }

    #[test]
    fn test_split_at() {
        let e = ObjectExtent::new(0, DiskOffset(0x8000), 0x4000, 0);
        let (left, right) = e.split_at(0x2000).test_unwrap();
        assert_eq!(left.physical.len, 0x2000);
        assert_eq!(right.physical.len, 0x2000);
        assert_eq!(right.logical_offset, 0x2000);
        assert_eq!(right.physical.offset.0, 0x8000 + 0x2000);
    }

    #[test]
    fn test_try_merge() {
        let mut a = ObjectExtent::new(0, DiskOffset(0), 0x1000, 0);
        let b = ObjectExtent::new(0x1000, DiskOffset(0x1000), 0x1000, 0);
        a.try_merge(&b).test_unwrap();
        assert_eq!(a.physical.len, 0x2000);
    }

    #[test]
    fn test_overlaps_logical() {
        let a = ObjectExtent::new(0, DiskOffset(0), 0x1000, 0);
        let b = ObjectExtent::new(0x800, DiskOffset(0x800), 0x1000, 0);
        let c = ObjectExtent::new(0x1000, DiskOffset(0x1000), 0x1000, 0);
        assert!(a.overlaps_logical(&b));
        assert!(!a.overlaps_logical(&c));
    }

    #[test]
    fn test_zero_len_invalid() {
        let e = ObjectExtent::new(0, DiskOffset(0), 0, 0);
        assert!(e.validate().is_err());
    }

    #[test]
    fn test_builder() {
        let e = ExtentBuilder::new()
            .logical_offset(0x2000)
            .disk_offset(0x8000)
            .len(0x1000)
            .cow()
            .build()
            .test_unwrap();
        assert!(e.is_cow());
        assert_eq!(e.logical_offset, 0x2000);
    }
}
