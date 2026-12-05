//! Base traits and types for chunk splitting (no_std).
//!
//! Defines the common interface for all chunking algorithms (CDC, fixed…)
//! as well as shared types: `DedupChunk`, `ChunkBoundary`, `ChunkStats`.
//!
//! RECUR-01: no recursion.
//! OOM-02  : try_reserve on all Vecs.
//! ARITH-02: checked/saturating/wrapping on all arithmetic.

use crate::fs::exofs::core::{ExofsError, ExofsResult};
use alloc::vec::Vec;

// ─────────────────────────────────────────────────────────────────────────────
// Constants
// ─────────────────────────────────────────────────────────────────────────────

/// Absolute minimum chunk size (1 KiB).
pub const CHUNK_MIN_SIZE: usize = 1024;
/// Target size of a CDC chunk (8 KiB).
pub const CHUNK_TARGET_SIZE: usize = 8192;
/// Absolute maximum chunk size (64 KiB).
pub const CHUNK_MAX_SIZE: usize = 65536;
/// Recommended chunk alignment (512 B, disk sector).
pub const CHUNK_ALIGN: usize = 512;
/// Maximum number of chunks per blob (OOM-02 limit).
pub const CHUNK_MAX_PER_BLOB: usize = 16384;

// ─────────────────────────────────────────────────────────────────────────────
// ChunkBoundary — chunk boundary in the data stream
// ─────────────────────────────────────────────────────────────────────────────

/// Describes a chunk boundary in a data stream.
///
/// `offset` is the starting byte in the original stream.
/// `length` is the chunk size in bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct ChunkBoundary {
    /// Start offset (in bytes) in the stream.
    pub offset: u64,
    /// Chunk length (in bytes).
    pub length: u32,
}

impl ChunkBoundary {
    /// Creates a boundary after invariant verification.
    ///
    /// ARITH-02: checked_add.
    pub fn new(offset: u64, length: u32) -> ExofsResult<Self> {
        if length == 0 {
            return Err(ExofsError::InvalidArgument);
        }
        if length as usize > CHUNK_MAX_SIZE {
            return Err(ExofsError::InvalidArgument);
        }
        // Verifies that offset + length does not overflow.
        offset
            .checked_add(length as u64)
            .ok_or(ExofsError::OffsetOverflow)?;
        Ok(Self { offset, length })
    }

    /// Returns the exclusive end offset (= offset + length).
    ///
    /// ARITH-02: checked_add.
    pub fn end_offset(&self) -> ExofsResult<u64> {
        self.offset
            .checked_add(self.length as u64)
            .ok_or(ExofsError::OffsetOverflow)
    }

    /// Returns `true` if this chunk contains the given offset.
    pub fn contains_offset(&self, off: u64) -> bool {
        off >= self.offset && (off - self.offset) < self.length as u64
    }

    /// Returns `true` if this chunk overlaps `other`.
    pub fn overlaps(&self, other: &Self) -> bool {
        self.offset < other.offset.saturating_add(other.length as u64)
            && other.offset < self.offset.saturating_add(self.length as u64)
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// DedupChunk — extracted chunk with fingerprint
// ─────────────────────────────────────────────────────────────────────────────

/// A data chunk extracted from a blob, with its metadata.
#[derive(Debug, Clone)]
pub struct DedupChunk {
    /// Position and size in the original stream.
    pub boundary: ChunkBoundary,
    /// Blake3 fingerprint of the chunk content.
    pub blake3: [u8; 32],
    /// Fast hash (XxHash64 or FNV) for preliminary filtering.
    pub fast_hash: u64,
    /// Raw chunk content (may be empty if only metadata is present).
    pub data: Vec<u8>,
}

impl DedupChunk {
    /// Creates a chunk with data.
    ///
    /// OOM-02: try_reserve.
    pub fn new(
        boundary: ChunkBoundary,
        blake3: [u8; 32],
        fast_hash: u64,
        raw: &[u8],
    ) -> ExofsResult<Self> {
        if raw.len() != boundary.length as usize {
            return Err(ExofsError::InvalidArgument);
        }
        let mut data: Vec<u8> = Vec::new();
        data.try_reserve(raw.len())
            .map_err(|_| ExofsError::NoMemory)?;
        data.extend_from_slice(raw);
        Ok(Self {
            boundary,
            blake3,
            fast_hash,
            data,
        })
    }

    /// Creates a chunk without data (metadata only).
    pub fn metadata_only(boundary: ChunkBoundary, blake3: [u8; 32], fast_hash: u64) -> Self {
        Self {
            boundary,
            blake3,
            fast_hash,
            data: Vec::new(),
        }
    }

    /// Returns `true` if data is present.
    pub fn has_data(&self) -> bool {
        !self.data.is_empty()
    }

    /// Declared size of the chunk.
    pub fn len(&self) -> u32 {
        self.boundary.length
    }

    /// Verifies that the data size matches `boundary.length`.
    pub fn is_consistent(&self) -> bool {
        self.data.is_empty() || self.data.len() == self.boundary.length as usize
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// ChunkKind — chunk category
// ─────────────────────────────────────────────────────────────────────────────

/// Functional category of a chunk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChunkKind {
    /// Ordinary data chunk.
    Data,
    /// Metadata chunk (blob header, file index…).
    Metadata,
    /// Starting chunk (beginning of blob).
    Prologue,
    /// Ending chunk (end of blob).
    Epilogue,
}

impl ChunkKind {
    /// Returns `true` if this chunk type can be deduplicated.
    pub fn is_deduplicable(self) -> bool {
        matches!(self, Self::Data)
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Chunker — common trait
// ─────────────────────────────────────────────────────────────────────────────

/// Common interface for all chunking algorithms.
///
/// RECUR-01: implementations must not use recursion.
pub trait Chunker {
    /// Splits `data` into a list of `DedupChunk`.
    ///
    /// OOM-02: implementations must use `try_reserve`.
    fn chunk(&self, data: &[u8]) -> ExofsResult<Vec<DedupChunk>>;

    /// Returns chunk boundaries without extracting data.
    fn boundaries(&self, data: &[u8]) -> ExofsResult<Vec<ChunkBoundary>>;

    /// Minimum chunk size supported by this algorithm.
    fn min_chunk_size(&self) -> usize;

    /// Maximum chunk size supported by this algorithm.
    fn max_chunk_size(&self) -> usize;

    /// Returns the number of chunks that would be produced for `data`.
    ///
    /// ARITH-02: checked_add in counting.
    fn count_chunks(&self, data: &[u8]) -> ExofsResult<usize> {
        Ok(self.boundaries(data)?.len())
    }

    /// Returns `true` if `data` exceeds `CHUNK_MAX_PER_BLOB` potential chunks.
    fn would_exceed_limit(&self, data: &[u8]) -> ExofsResult<bool> {
        Ok(self.count_chunks(data)? > CHUNK_MAX_PER_BLOB)
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// ChunkStats — chunking statistics
// ─────────────────────────────────────────────────────────────────────────────

/// Chunking statistics produced for a blob.
#[derive(Debug, Clone, Default)]
pub struct ChunkStats {
    /// Total number of chunks produced.
    pub total_chunks: usize,
    /// Observed minimum size.
    pub min_chunk_size: u32,
    /// Observed maximum size.
    pub max_chunk_size: u32,
    /// Average size (approximated, integer).
    pub avg_chunk_size: u32,
    /// Total size of chunked data.
    pub total_bytes: u64,
}

impl ChunkStats {
    /// Computes statistics from a list of boundaries.
    ///
    /// ARITH-02: checked_add for total_bytes.
    pub fn from_boundaries(bounds: &[ChunkBoundary]) -> ExofsResult<Self> {
        if bounds.is_empty() {
            return Ok(Self::default());
        }
        let mut min_s: u32 = u32::MAX;
        let mut max_s: u32 = 0;
        let mut total_bytes: u64 = 0;
        for b in bounds {
            if b.length < min_s {
                min_s = b.length;
            }
            if b.length > max_s {
                max_s = b.length;
            }
            total_bytes = total_bytes
                .checked_add(b.length as u64)
                .ok_or(ExofsError::OffsetOverflow)?;
        }
        let avg = total_bytes.checked_div(bounds.len() as u64).unwrap_or(0);
        Ok(Self {
            total_chunks: bounds.len(),
            min_chunk_size: min_s,
            max_chunk_size: max_s,
            avg_chunk_size: avg as u32,
            total_bytes,
        })
    }

    /// Computes statistics from a list of chunks.
    pub fn from_chunks(chunks: &[DedupChunk]) -> ExofsResult<Self> {
        let bounds: Vec<ChunkBoundary> = chunks.iter().map(|c| c.boundary).collect();
        Self::from_boundaries(&bounds)
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// ChunkList — chunk list with indexed access
// ─────────────────────────────────────────────────────────────────────────────

/// Chunk container with indexed access and offset lookup.
pub struct ChunkList {
    chunks: Vec<DedupChunk>,
}

impl ChunkList {
    /// Creates an empty list.
    pub fn new() -> Self {
        Self { chunks: Vec::new() }
    }

    /// Creates from an existing vector.
    pub fn from_vec(chunks: Vec<DedupChunk>) -> Self {
        Self { chunks }
    }

    /// Appends a chunk.
    ///
    /// OOM-02: try_reserve.
    pub fn push(&mut self, chunk: DedupChunk) -> ExofsResult<()> {
        self.chunks
            .try_reserve(1)
            .map_err(|_| ExofsError::NoMemory)?;
        self.chunks.push(chunk);
        Ok(())
    }

    /// Returns the chunk at index `i`.
    pub fn get(&self, i: usize) -> Option<&DedupChunk> {
        self.chunks.get(i)
    }

    /// Returns the chunk containing offset `off`.
    ///
    /// RECUR-01: iterative linear search.
    pub fn find_by_offset(&self, off: u64) -> Option<&DedupChunk> {
        self.chunks.iter().find(|c| c.boundary.contains_offset(off))
    }

    /// Number of chunks.
    pub fn len(&self) -> usize {
        self.chunks.len()
    }

    /// `true` if empty.
    pub fn is_empty(&self) -> bool {
        self.chunks.is_empty()
    }

    /// Iterator over chunks.
    pub fn iter(&self) -> core::slice::Iter<'_, DedupChunk> {
        self.chunks.iter()
    }

    /// List statistics.
    pub fn stats(&self) -> ExofsResult<ChunkStats> {
        ChunkStats::from_chunks(&self.chunks)
    }

    /// Returns chunks whose size is below minimum.
    ///
    /// OOM-02: try_reserve.
    pub fn undersized_chunks(&self, min: usize) -> ExofsResult<Vec<usize>> {
        let mut out: Vec<usize> = Vec::new();
        out.try_reserve(self.chunks.len())
            .map_err(|_| ExofsError::NoMemory)?;
        for (i, c) in self.chunks.iter().enumerate() {
            if (c.boundary.length as usize) < min {
                out.push(i);
            }
        }
        Ok(out)
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Utilities
// ─────────────────────────────────────────────────────────────────────────────

/// Aligns `size` to `align` (rounded up).
///
/// ARITH-02: checked_add, wrapping_sub.
pub fn align_up(size: usize, align: usize) -> ExofsResult<usize> {
    if align == 0 {
        return Err(ExofsError::InvalidArgument);
    }
    let mask = align.wrapping_sub(1);
    size.checked_add(mask)
        .map(|v| v & !mask)
        .ok_or(ExofsError::OffsetOverflow)
}

/// Verifies that boundaries do not overlap and cover [0, total).
///
/// ARITH-02 / RECUR-01.
pub fn validate_boundaries(bounds: &[ChunkBoundary], total: u64) -> ExofsResult<()> {
    if bounds.is_empty() {
        return Ok(());
    }
    let mut cursor: u64 = 0;
    for b in bounds {
        if b.offset != cursor {
            return Err(ExofsError::CorruptedStructure);
        }
        cursor = cursor
            .checked_add(b.length as u64)
            .ok_or(ExofsError::OffsetOverflow)?;
    }
    if cursor != total {
        return Err(ExofsError::CorruptedStructure);
    }
    Ok(())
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
    fn test_chunk_boundary_new_ok() {
        let b = ChunkBoundary::new(0, 4096).test_unwrap();
        assert_eq!(b.length, 4096);
        assert_eq!(b.end_offset().test_unwrap(), 4096);
    }

    #[test]
    fn test_chunk_boundary_zero_size() {
        assert!(ChunkBoundary::new(0, 0).is_err());
    }

    #[test]
    fn test_chunk_boundary_too_large() {
        assert!(ChunkBoundary::new(0, (CHUNK_MAX_SIZE + 1) as u32).is_err());
    }

    #[test]
    fn test_chunk_boundary_contains_offset() {
        let b = ChunkBoundary::new(100, 50).test_unwrap();
        assert!(b.contains_offset(100));
        assert!(b.contains_offset(149));
        assert!(!b.contains_offset(150));
        assert!(!b.contains_offset(99));
    }

    #[test]
    fn test_chunk_boundary_overlap() {
        let b1 = ChunkBoundary::new(0, 100).test_unwrap();
        let b2 = ChunkBoundary::new(50, 100).test_unwrap();
        let b3 = ChunkBoundary::new(100, 100).test_unwrap();
        assert!(b1.overlaps(&b2));
        assert!(!b1.overlaps(&b3));
    }

    #[test]
    fn test_dedup_chunk_new_ok() {
        let b = ChunkBoundary::new(0, 4).test_unwrap();
        let c = DedupChunk::new(b, [0u8; 32], 42, &[1, 2, 3, 4]).test_unwrap();
        assert!(c.has_data());
        assert!(c.is_consistent());
    }

    #[test]
    fn test_dedup_chunk_size_mismatch() {
        let b = ChunkBoundary::new(0, 4).test_unwrap();
        assert!(DedupChunk::new(b, [0u8; 32], 0, &[1, 2, 3]).is_err());
    }

    #[test]
    fn test_chunk_stats_from_boundaries() {
        let bs = alloc::vec![
            ChunkBoundary::new(0, 100).test_unwrap(),
            ChunkBoundary::new(100, 200).test_unwrap(),
            ChunkBoundary::new(300, 150).test_unwrap(),
        ];
        let s = ChunkStats::from_boundaries(&bs).test_unwrap();
        assert_eq!(s.total_chunks, 3);
        assert_eq!(s.min_chunk_size, 100);
        assert_eq!(s.max_chunk_size, 200);
        assert_eq!(s.total_bytes, 450);
    }

    #[test]
    fn test_validate_boundaries_ok() {
        let bs = alloc::vec![
            ChunkBoundary::new(0, 100).test_unwrap(),
            ChunkBoundary::new(100, 50).test_unwrap(),
        ];
        assert!(validate_boundaries(&bs, 150).is_ok());
    }

    #[test]
    fn test_validate_boundaries_gap() {
        let bs = alloc::vec![
            ChunkBoundary::new(0, 100).test_unwrap(),
            ChunkBoundary::new(110, 50).test_unwrap(),
        ];
        assert!(validate_boundaries(&bs, 160).is_err());
    }

    #[test]
    fn test_align_up() {
        assert_eq!(align_up(100, 512).test_unwrap(), 512);
        assert_eq!(align_up(512, 512).test_unwrap(), 512);
        assert_eq!(align_up(513, 512).test_unwrap(), 1024);
    }

    #[test]
    fn test_chunk_list_find_by_offset() {
        let mut list = ChunkList::new();
        let b = ChunkBoundary::new(0, 10).test_unwrap();
        list.push(DedupChunk::metadata_only(b, [0u8; 32], 0))
            .test_unwrap();
        assert!(list.find_by_offset(5).is_some());
        assert!(list.find_by_offset(10).is_none());
    }

    #[test]
    fn test_chunk_kind_deduplicable() {
        assert!(ChunkKind::Data.is_deduplicable());
        assert!(!ChunkKind::Metadata.is_deduplicable());
    }
}
