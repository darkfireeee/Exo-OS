// SPDX-License-Identifier: GPL-3.0
// ExoFS — physical_ref.rs
// Typed reference to the physical resource of a LogicalObject.
// Rules:
//   REFCNT-01 : the ref-count lives in PhysicalBlobInMemory, not here
//   SEC-04    : never include secret content in logs/stats
//   ARITH-02  : checked_add / saturating_*

use alloc::sync::Arc;
use core::fmt;

use crate::fs::exofs::core::{BlobId, DiskOffset, ExofsError, ExofsResult};
use crate::fs::exofs::objects::inline_data::InlineData;
use crate::fs::exofs::objects::physical_blob::PhysicalBlobInMemory;

// ── PhysicalRef ────────────────────────────────────────────────────────────────

/// Reference to the physical resource of a `LogicalObject`.
///
/// A `LogicalObject` can store its data in three ways:
/// - **Blob**: pointer to a shared (deduplicated) `PhysicalBlobInMemory`.
/// - **Inline**: data embedded directly inside the object (< 512 B).
/// - **Empty**: no data (pure metadata object, empty directory, ...).
///
/// The `Blob` variant holds an `Arc<PhysicalBlobInMemory>`; the P-Blob's
/// lifetime is therefore tied to this `PhysicalRef`.
#[derive(Clone)]
pub enum PhysicalRef {
    /// Data persisted in an external P-Blob (deduplicated or not).
    ///
    /// Per spec 2.2, `Unique` vs `Shared` is indicated via the
    /// `LogicalObject` flags. Both are unified into `Blob` here.
    Blob(Arc<PhysicalBlobInMemory>),

    /// Data embedded in the `LogicalObject` (< `INLINE_DATA_MAX`).
    Inline(InlineData),

    /// Object without data (pure metadata, empty directory, counter, ...).
    Empty,
}

impl PhysicalRef {
    // ── Constructors ─────────────────────────────────────────────────────────

    /// Creates a `PhysicalRef` pointing to a P-Blob.
    #[inline]
    pub fn from_blob(blob: Arc<PhysicalBlobInMemory>) -> Self {
        Self::Blob(blob)
    }

    /// Creates an inline `PhysicalRef` from raw data.
    ///
    /// Returns `ExofsError::InlineTooLarge` if `data` exceeds 512 bytes.
    pub fn from_inline_data(data: &[u8]) -> ExofsResult<Self> {
        let id = InlineData::from_slice(data)?;
        Ok(Self::Inline(id))
    }

    /// Creates an empty `PhysicalRef`.
    #[inline]
    pub fn empty() -> Self {
        Self::Empty
    }

    // ── Queries ───────────────────────────────────────────────────────────────

    /// Returns the `BlobId` if the reference is a P-Blob.
    pub fn blob_id(&self) -> Option<BlobId> {
        match self {
            Self::Blob(b) => Some(b.blob_id),
            _ => None,
        }
    }

    /// Returns the disk offset if the reference is a P-Blob.
    pub fn disk_offset(&self) -> Option<DiskOffset> {
        match self {
            Self::Blob(b) => Some(b.data_offset),
            _ => None,
        }
    }

    /// Returns the logical data size (in bytes).
    ///
    /// - Blob   → `data_size` (data on disk).
    /// - Inline → length of inline data.
    /// - Empty  → 0.
    pub fn size(&self) -> u64 {
        match self {
            Self::Blob(b) => b.data_size,
            Self::Inline(d) => d.len() as u64,
            Self::Empty => 0,
        }
    }

    /// Returns the original size (before compression).
    pub fn original_size(&self) -> u64 {
        match self {
            Self::Blob(b) => b.original_size,
            Self::Inline(d) => d.len() as u64,
            Self::Empty => 0,
        }
    }

    /// Returns `true` if the reference is a P-Blob.
    #[inline]
    pub fn is_blob(&self) -> bool {
        matches!(self, Self::Blob(_))
    }

    /// Returns `true` if the data is inline.
    #[inline]
    pub fn is_inline(&self) -> bool {
        matches!(self, Self::Inline(_))
    }

    /// Returns `true` if the object has no data.
    #[inline]
    pub fn is_empty(&self) -> bool {
        matches!(self, Self::Empty)
    }

    /// Returns the underlying P-Blob, if present.
    pub fn as_blob(&self) -> Option<&Arc<PhysicalBlobInMemory>> {
        match self {
            Self::Blob(b) => Some(b),
            _ => None,
        }
    }

    /// Returns the inline data, if present.
    pub fn as_inline(&self) -> Option<&InlineData> {
        match self {
            Self::Inline(d) => Some(d),
            _ => None,
        }
    }

    /// Returns mutable inline data, if present.
    pub fn as_inline_mut(&mut self) -> Option<&mut InlineData> {
        match self {
            Self::Inline(d) => Some(d),
            _ => None,
        }
    }

    // ── Ref-count operations (delegation) ────────────────────────────────────

    /// Increments the P-Blob ref-count, if applicable.
    pub fn inc_ref(&self) {
        if let Self::Blob(b) = self {
            b.inc_ref();
        }
    }

    /// Decrements the P-Blob ref-count, if applicable.
    ///
    pub fn dec_ref(&self) -> ExofsResult<u32> {
        match self {
            Self::Blob(b) => b.dec_ref(),
            _ => Ok(0),
        }
    }

    /// Returns the current ref-count.
    pub fn ref_count(&self) -> u32 {
        match self {
            Self::Blob(b) => b.ref_count(),
            _ => 0,
        }
    }

    // ── Verification ──────────────────────────────────────────────────────────

    /// Verifies that content `data` matches `blob_id` (HASH-01).
    ///
    /// For non-Blob variants, checks inline match or emptiness.
    pub fn verify_content(&self, data: &[u8]) -> bool {
        match self {
            Self::Blob(b) => b.verify_content(data),
            Self::Inline(d) => d.ct_eq(data) || d.verify_hash(),
            Self::Empty => data.is_empty(),
        }
    }

    // ── Validation ────────────────────────────────────────────────────────────

    /// Validates the consistency of the physical reference.
    pub fn validate(&self) -> ExofsResult<()> {
        match self {
            Self::Blob(b) => {
                if b.data_size == 0 && b.original_size == 0 {
                    return Err(ExofsError::Corrupt);
                }
                Ok(())
            }
            Self::Inline(d) => d.validate(),
            Self::Empty => Ok(()),
        }
    }

    // ── Conversion ────────────────────────────────────────────────────────────

    /// Attempts to convert an `Inline` to a `Blob` by providing the
    /// pre-allocated blob. Returns `Err` if the reference is not `Inline`.
    pub fn promote_to_blob(&mut self, blob: Arc<PhysicalBlobInMemory>) -> ExofsResult<()> {
        if !self.is_inline() {
            return Err(ExofsError::InvalidArgument);
        }
        *self = Self::Blob(blob);
        Ok(())
    }

    /// Returns a text description of the reference kind.
    pub fn kind_str(&self) -> &'static str {
        match self {
            Self::Blob(_) => "blob",
            Self::Inline(_) => "inline",
            Self::Empty => "empty",
        }
    }
}

// ── Display / Debug ────────────────────────────────────────────────────────────

impl fmt::Display for PhysicalRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Blob(b) => {
                // SEC-04: display offset and size, never content.
                write!(
                    f,
                    "PhysicalRef::Blob {{ offset: {:#x}, size: {}, refs: {} }}",
                    b.data_offset.0,
                    b.data_size,
                    b.ref_count(),
                )
            }
            Self::Inline(d) => {
                write!(f, "PhysicalRef::Inline {{ len: {} }}", d.len())
            }
            Self::Empty => f.write_str("PhysicalRef::Empty"),
        }
    }
}

impl fmt::Debug for PhysicalRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

// ── PhysicalRefStats ───────────────────────────────────────────────────────────

/// Statistics for `PhysicalRef` transitions.
#[derive(Default, Debug, Clone)]
pub struct PhysicalRefStats {
    /// Number of refs created (all variants).
    pub created: u64,
    /// Number of Blob refs created.
    pub blob_refs: u64,
    /// Number of Inline refs created.
    pub inline_refs: u64,
    /// Number of inline→blob promotions.
    pub promotions: u64,
    /// Number of validation errors.
    pub validate_errors: u64,
    /// Number of successful content verifications.
    pub verify_ok: u64,
    /// Number of verification errors.
    pub verify_errors: u64,
}

impl PhysicalRefStats {
    pub const fn new() -> Self {
        Self {
            created: 0,
            blob_refs: 0,
            inline_refs: 0,
            promotions: 0,
            validate_errors: 0,
            verify_ok: 0,
            verify_errors: 0,
        }
    }
}

impl fmt::Display for PhysicalRefStats {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "PhysicalRefStats {{ created: {}, blobs: {}, inline: {}, \
             promotions: {}, verify_ok: {}, verify_err: {} }}",
            self.created,
            self.blob_refs,
            self.inline_refs,
            self.promotions,
            self.verify_ok,
            self.verify_errors,
        )
    }
}

// ── Tests ──────────────────────────────────────────────────────────────────────

#[cfg(test)]
use crate::fs::exofs::test_support::TestUnwrapExt;
#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::exofs::core::EpochId;
    use crate::fs::exofs::objects::physical_blob::CompressionType;

    fn make_blob_ref() -> Arc<PhysicalBlobInMemory> {
        Arc::new(PhysicalBlobInMemory::new(
            DiskOffset(0x10000),
            b"test data",
            9,
            CompressionType::None,
            EpochId(1),
        ))
    }

    #[test]
    fn test_blob_ref_basics() {
        let r = PhysicalRef::from_blob(make_blob_ref());
        assert!(r.is_blob());
        assert!(!r.is_inline());
        assert_eq!(r.size(), 9);
        assert!(r.blob_id().is_some());
    }

    #[test]
    fn test_inline_ref() {
        let r = PhysicalRef::from_inline_data(b"hello").test_unwrap();
        assert!(r.is_inline());
        assert_eq!(r.size(), 5);
        assert!(r.blob_id().is_none());
    }

    #[test]
    fn test_empty_ref() {
        let r = PhysicalRef::empty();
        assert!(r.is_empty());
        assert_eq!(r.size(), 0);
        assert!(r.verify_content(b""));
    }

    #[test]
    fn test_inline_too_large() {
        let big = [0u8; 513];
        assert!(PhysicalRef::from_inline_data(&big).is_err());
    }

    #[test]
    fn test_dec_ref_via_physical_ref() {
        let b = make_blob_ref();
        let r = PhysicalRef::from_blob(Arc::clone(&b));
        r.inc_ref();
        assert_eq!(b.ref_count(), 2);
        r.dec_ref().test_unwrap();
        assert_eq!(b.ref_count(), 1);
    }

    #[test]
    fn test_verify_blob_content() {
        let data = b"verify me";
        let b = Arc::new(PhysicalBlobInMemory::new(
            DiskOffset(0),
            data,
            data.len() as u64,
            CompressionType::None,
            EpochId(1),
        ));
        let r = PhysicalRef::from_blob(b);
        assert!(r.verify_content(data));
        assert!(!r.verify_content(b"wrong"));
    }
}
