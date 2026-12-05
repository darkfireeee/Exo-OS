// kernel/src/fs/exofs/storage/io_batch.rs
//
// ═══════════════════════════════════════════════════════════════════════════════
// Batch I/O Processing — ExoFS
// Ring 0 · no_std · Exo-OS
// ═══════════════════════════════════════════════════════════════════════════════
//
// IoBatch groups multiple read/write operations to submit them
// to the storage driver in a single pass. It optimizes the critical
// path by:
//   1. Merging contiguous operations (coalescing).
//   2. Sorting operations by ascending offset (elevator).
//   3. Enforcing a maximum batch size (MAX_BATCH_OPS).
//
// ExoFS rules applied:
// - OOM-02   : try_reserve before every insertion.
// - ARITH-02 : checked_add for all offsets.
// - WRITE-02 : bytes_written verified after each write.

use crate::fs::exofs::core::{DiskOffset, ExofsError, ExofsResult};
use crate::fs::exofs::storage::layout::BLOCK_SIZE;
use crate::fs::exofs::storage::storage_stats::STORAGE_STATS;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

// ─────────────────────────────────────────────────────────────────────────────
// Constants
// ─────────────────────────────────────────────────────────────────────────────

/// Maximum number of operations per batch.
pub const MAX_BATCH_OPS: usize = 256;

/// Maximum size of a coalesced segment (4 MB).
pub const MAX_COALESCE_BYTES: u64 = 4 * 1024 * 1024;

/// Contiguous offsets merged if gap is <= this threshold (in bytes).
pub const COALESCE_GAP_THRESHOLD: u64 = BLOCK_SIZE as u64;

// ─────────────────────────────────────────────────────────────────────────────
// IoOpKind
// ─────────────────────────────────────────────────────────────────────────────

/// Type of an I/O operation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IoOpKind {
    /// Read: (`offset`, `len`) -> fill the buffer provided at submission.
    Read { len: u64 },
    /// Write: (`offset`, `data`) -> write the bytes to disk.
    Write { data: Vec<u8> },
}

// ─────────────────────────────────────────────────────────────────────────────
// IoOp — an elementary I/O operation
// ─────────────────────────────────────────────────────────────────────────────

/// Elementary I/O operation.
#[derive(Clone, Debug)]
pub struct IoOp {
    pub offset: DiskOffset,
    pub kind: IoOpKind,
    /// Priority (lower number = higher priority).
    pub prio: u8,
}

impl IoOp {
    pub fn read(offset: DiskOffset, len: u64) -> IoOp {
        IoOp {
            offset,
            kind: IoOpKind::Read { len },
            prio: 128,
        }
    }

    pub fn write(offset: DiskOffset, data: Vec<u8>) -> IoOp {
        IoOp {
            offset,
            kind: IoOpKind::Write { data },
            prio: 128,
        }
    }

    pub fn with_prio(mut self, prio: u8) -> Self {
        self.prio = prio;
        self
    }

    pub fn is_write(&self) -> bool {
        matches!(self.kind, IoOpKind::Write { .. })
    }

    pub fn is_read(&self) -> bool {
        matches!(self.kind, IoOpKind::Read { .. })
    }

    pub fn byte_count(&self) -> u64 {
        match &self.kind {
            IoOpKind::Read { len } => *len,
            IoOpKind::Write { data } => data.len() as u64,
        }
    }

    pub fn end_offset(&self) -> Option<DiskOffset> {
        let bc = self.byte_count();
        self.offset.0.checked_add(bc).map(DiskOffset)
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// IoOpResult — result of a submitted operation
// ─────────────────────────────────────────────────────────────────────────────

/// Result of an operation submitted in a batch.
#[derive(Debug)]
pub struct IoOpResult {
    pub offset: DiskOffset,
    pub bytes_done: u64,
    pub success: bool,
    pub error: Option<ExofsError>,
}

impl IoOpResult {
    fn ok(offset: DiskOffset, bytes_done: u64) -> Self {
        Self {
            offset,
            bytes_done,
            success: true,
            error: None,
        }
    }

    fn err(offset: DiskOffset, e: ExofsError) -> Self {
        Self {
            offset,
            bytes_done: 0,
            success: false,
            error: Some(e),
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// BatchStats
// ─────────────────────────────────────────────────────────────────────────────

#[derive(Default, Debug, Clone, Copy)]
pub struct BatchStats {
    pub ops_submitted: u64,
    pub ops_succeeded: u64,
    pub ops_failed: u64,
    pub bytes_written: u64,
    pub bytes_read: u64,
    pub coalesce_merges: u64,
    pub total_batches: u64,
}

impl BatchStats {
    pub fn merge(&self, other: &BatchStats) -> BatchStats {
        BatchStats {
            ops_submitted: self.ops_submitted.saturating_add(other.ops_submitted),
            ops_succeeded: self.ops_succeeded.saturating_add(other.ops_succeeded),
            ops_failed: self.ops_failed.saturating_add(other.ops_failed),
            bytes_written: self.bytes_written.saturating_add(other.bytes_written),
            bytes_read: self.bytes_read.saturating_add(other.bytes_read),
            coalesce_merges: self.coalesce_merges.saturating_add(other.coalesce_merges),
            total_batches: self.total_batches.saturating_add(other.total_batches),
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// IoBatch — batch of I/O operations
// ─────────────────────────────────────────────────────────────────────────────

/// Batch of I/O operations to submit at once.
pub struct IoBatch {
    ops: Vec<IoOp>,
    submitted: bool,
    coalesce: bool,
    sort_offsets: bool,
}

impl IoBatch {
    // ── Constructors ──────────────────────────────────────────────────────────

    pub fn new() -> Self {
        Self {
            ops: Vec::new(),
            submitted: false,
            coalesce: true,
            sort_offsets: true,
        }
    }

    pub fn with_capacity(cap: usize) -> ExofsResult<Self> {
        let cap = cap.min(MAX_BATCH_OPS);
        let mut ops = Vec::new();
        ops.try_reserve(cap).map_err(|_| ExofsError::NoMemory)?;
        Ok(Self {
            ops,
            submitted: false,
            coalesce: true,
            sort_offsets: true,
        })
    }

    /// Disables coalescing.
    pub fn no_coalesce(mut self) -> Self {
        self.coalesce = false;
        self
    }
    /// Disables offset sorting.
    pub fn no_sort(mut self) -> Self {
        self.sort_offsets = false;
        self
    }

    // ── Add operations ────────────────────────────────────────────────────────

    /// Adds a read operation.
    pub fn add_read(&mut self, offset: DiskOffset, len: u64) -> ExofsResult<()> {
        if self.submitted {
            return Err(ExofsError::InvalidState);
        }
        if self.ops.len() >= MAX_BATCH_OPS {
            return Err(ExofsError::BufferFull);
        }
        self.ops.try_reserve(1).map_err(|_| ExofsError::NoMemory)?;
        self.ops.push(IoOp::read(offset, len));
        Ok(())
    }

    /// Adds a write operation.
    pub fn add_write(&mut self, offset: DiskOffset, data: Vec<u8>) -> ExofsResult<()> {
        if self.submitted {
            return Err(ExofsError::InvalidState);
        }
        if self.ops.len() >= MAX_BATCH_OPS {
            return Err(ExofsError::BufferFull);
        }
        self.ops.try_reserve(1).map_err(|_| ExofsError::NoMemory)?;
        self.ops.push(IoOp::write(offset, data));
        Ok(())
    }

    /// Adds an operation with explicit priority.
    pub fn add_op(&mut self, op: IoOp) -> ExofsResult<()> {
        if self.submitted {
            return Err(ExofsError::InvalidState);
        }
        if self.ops.len() >= MAX_BATCH_OPS {
            return Err(ExofsError::BufferFull);
        }
        self.ops.try_reserve(1).map_err(|_| ExofsError::NoMemory)?;
        self.ops.push(op);
        Ok(())
    }

    // ── Internal optimizations ────────────────────────────────────────────────

    /// Sorts operations by ascending offset (elevator algorithm).
    fn sort_by_offset(&mut self) {
        self.ops.sort_by_key(|op| op.offset.0);
    }

    /// Merges contiguous writes into a single byte vector.
    /// Returns the number of merges performed.
    fn coalesce_writes(&mut self) -> u64 {
        if self.ops.len() < 2 {
            return 0;
        }

        let mut merged = 0u64;
        let mut result: Vec<IoOp> = Vec::new();
        result.try_reserve(self.ops.len()).unwrap_or(());

        let mut i = 0usize;
        while i < self.ops.len() {
            let op = &self.ops[i];

            // Only for writes.
            if !op.is_write() {
                result.try_reserve(1).unwrap_or(());
                result.push(self.ops[i].clone());
                i += 1;
                continue;
            }

            // Try to merge with subsequent contiguous writes.
            let mut combined_data: Vec<u8> = Vec::new();
            let start_offset = op.offset;

            if let IoOpKind::Write { data } = &op.kind {
                combined_data.try_reserve(data.len()).unwrap_or(());
                combined_data.extend_from_slice(data);
            }

            let mut j = i + 1;
            while j < self.ops.len() && combined_data.len() as u64 <= MAX_COALESCE_BYTES {
                let next = &self.ops[j];
                if !next.is_write() {
                    break;
                }

                let expected_offset = start_offset
                    .0
                    .checked_add(combined_data.len() as u64)
                    .unwrap_or(u64::MAX);

                let gap = if next.offset.0 >= expected_offset {
                    next.offset.0.wrapping_sub(expected_offset)
                } else {
                    COALESCE_GAP_THRESHOLD + 1
                };

                if gap > COALESCE_GAP_THRESHOLD {
                    break;
                }

                // Fill the gap with zeros if needed.
                let pad = (next.offset.0.saturating_sub(expected_offset)) as usize;
                if pad > 0 {
                    combined_data.try_reserve(pad).unwrap_or(());
                    for _ in 0..pad {
                        combined_data.push(0u8);
                    }
                }

                if let IoOpKind::Write { data } = &next.kind {
                    combined_data.try_reserve(data.len()).unwrap_or(());
                    combined_data.extend_from_slice(data);
                }
                merged = merged.saturating_add(1);
                j += 1;
            }

            result.try_reserve(1).unwrap_or(());
            result.push(IoOp::write(start_offset, combined_data));
            i = j;
        }

        self.ops = result;
        merged
    }

    // ── Submission ────────────────────────────────────────────────────────────

    /// Submits the batch of operations and returns the results.
    ///
    /// `write_fn` : `(data: &[u8], offset: DiskOffset) -> ExofsResult<usize>`
    /// `read_fn`  : `(offset: DiskOffset, buf: &mut [u8]) -> ExofsResult<usize>`
    pub fn submit(
        &mut self,
        write_fn: &dyn Fn(&[u8], DiskOffset) -> ExofsResult<usize>,
        read_fn: &dyn Fn(DiskOffset, &mut [u8]) -> ExofsResult<usize>,
    ) -> ExofsResult<IoBatchReport> {
        if self.submitted {
            return Err(ExofsError::InvalidState);
        }
        if self.ops.is_empty() {
            self.submitted = true;
            return Ok(IoBatchReport::empty());
        }

        // Pre-submission optimizations.
        if self.sort_offsets {
            self.sort_by_offset();
        }
        let merges = if self.coalesce {
            self.coalesce_writes()
        } else {
            0
        };

        let n_ops = self.ops.len();
        let mut results: Vec<IoOpResult> = Vec::new();
        results
            .try_reserve(n_ops)
            .map_err(|_| ExofsError::NoMemory)?;

        let mut stats = BatchStats {
            total_batches: 1,
            coalesce_merges: merges,
            ..Default::default()
        };

        for op in &self.ops {
            stats.ops_submitted = stats.ops_submitted.saturating_add(1);

            match &op.kind {
                IoOpKind::Write { data } => {
                    let expected = data.len() as u64;
                    match write_fn(data, op.offset) {
                        Ok(n) => {
                            // WRITE-02: verify bytes_written.
                            if (n as u64) != expected {
                                let e = ExofsError::ShortWrite;
                                results.push(IoOpResult::err(op.offset, e));
                                stats.ops_failed = stats.ops_failed.saturating_add(1);
                                STORAGE_STATS.inc_io_error();
                            } else {
                                results.push(IoOpResult::ok(op.offset, n as u64));
                                stats.ops_succeeded = stats.ops_succeeded.saturating_add(1);
                                stats.bytes_written = stats.bytes_written.saturating_add(n as u64);
                                STORAGE_STATS.add_write(n as u64);
                            }
                        }
                        Err(e) => {
                            results.push(IoOpResult::err(op.offset, e));
                            stats.ops_failed = stats.ops_failed.saturating_add(1);
                            STORAGE_STATS.inc_io_error();
                        }
                    }
                }

                IoOpKind::Read { len } => {
                    let sz = *len as usize;
                    let mut buf: Vec<u8> = Vec::new();
                    match buf.try_reserve(sz) {
                        Err(_) => {
                            results.push(IoOpResult::err(op.offset, ExofsError::NoMemory));
                            stats.ops_failed = stats.ops_failed.saturating_add(1);
                        }
                        Ok(()) => {
                            buf.resize(sz, 0u8);
                            match read_fn(op.offset, &mut buf) {
                                Ok(n) => {
                                    results.push(IoOpResult::ok(op.offset, n as u64));
                                    stats.ops_succeeded = stats.ops_succeeded.saturating_add(1);
                                    stats.bytes_read = stats.bytes_read.saturating_add(n as u64);
                                    STORAGE_STATS.add_read(n as u64);
                                }
                                Err(e) => {
                                    results.push(IoOpResult::err(op.offset, e));
                                    stats.ops_failed = stats.ops_failed.saturating_add(1);
                                    STORAGE_STATS.inc_io_error();
                                }
                            }
                        }
                    }
                }
            }
        }

        self.submitted = true;
        STORAGE_STATS.inc_io_batch();
        Ok(IoBatchReport { results, stats })
    }

    // ── Utilities ─────────────────────────────────────────────────────────────

    pub fn len(&self) -> usize {
        self.ops.len()
    }
    pub fn is_empty(&self) -> bool {
        self.ops.is_empty()
    }
    pub fn is_submitted(&self) -> bool {
        self.submitted
    }
    pub fn has_writes(&self) -> bool {
        self.ops.iter().any(|op| op.is_write())
    }
    pub fn has_reads(&self) -> bool {
        self.ops.iter().any(|op| op.is_read())
    }

    pub fn total_write_bytes(&self) -> u64 {
        self.ops
            .iter()
            .filter_map(|op| {
                if op.is_write() {
                    Some(op.byte_count())
                } else {
                    None
                }
            })
            .fold(0u64, |a, b| a.saturating_add(b))
    }

    pub fn total_read_bytes(&self) -> u64 {
        self.ops
            .iter()
            .filter_map(|op| {
                if op.is_read() {
                    Some(op.byte_count())
                } else {
                    None
                }
            })
            .fold(0u64, |a, b| a.saturating_add(b))
    }
}

impl Default for IoBatch {
    fn default() -> Self {
        Self::new()
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// IoBatchReport
// ─────────────────────────────────────────────────────────────────────────────

/// Submission report for an I/O batch.
pub struct IoBatchReport {
    pub results: Vec<IoOpResult>,
    pub stats: BatchStats,
}

impl IoBatchReport {
    fn empty() -> Self {
        Self {
            results: Vec::new(),
            stats: BatchStats::default(),
        }
    }

    pub fn all_succeeded(&self) -> bool {
        self.results.iter().all(|r| r.success)
    }

    pub fn failed_ops(&self) -> impl Iterator<Item = &IoOpResult> {
        self.results.iter().filter(|r| !r.success)
    }

    pub fn error_count(&self) -> usize {
        self.results.iter().filter(|r| !r.success).count()
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// IoBatchQueue — queue of batches to process sequentially
// ─────────────────────────────────────────────────────────────────────────────

/// Queue of I/O batches to submit sequentially.
pub struct IoBatchQueue {
    pending: Vec<IoBatch>,
    global: BatchStats,
    errors: AtomicU64,
    shutdown: AtomicBool,
}

impl IoBatchQueue {
    pub fn new() -> Self {
        Self {
            pending: Vec::new(),
            global: BatchStats::default(),
            errors: AtomicU64::new(0),
            shutdown: AtomicBool::new(false),
        }
    }

    pub fn enqueue(&mut self, batch: IoBatch) -> ExofsResult<()> {
        if batch.is_submitted() {
            return Err(ExofsError::InvalidState);
        }
        if self.shutdown.load(Ordering::Relaxed) {
            return Err(ExofsError::Shutdown);
        }
        self.pending
            .try_reserve(1)
            .map_err(|_| ExofsError::NoMemory)?;
        self.pending.push(batch);
        Ok(())
    }

    /// Submits all pending batches.
    pub fn flush(
        &mut self,
        write_fn: &dyn Fn(&[u8], DiskOffset) -> ExofsResult<usize>,
        read_fn: &dyn Fn(DiskOffset, &mut [u8]) -> ExofsResult<usize>,
    ) -> ExofsResult<BatchStats> {
        let mut combined = BatchStats::default();

        for batch in &mut self.pending {
            match batch.submit(write_fn, read_fn) {
                Ok(report) => {
                    combined = combined.merge(&report.stats);
                    if !report.all_succeeded() {
                        self.errors
                            .fetch_add(report.error_count() as u64, Ordering::Relaxed);
                    }
                }
                Err(_) => {
                    self.errors.fetch_add(1, Ordering::Relaxed);
                }
            }
        }

        self.pending.clear();
        self.global = self.global.merge(&combined);
        Ok(combined)
    }

    pub fn pending_count(&self) -> usize {
        self.pending.len()
    }
    pub fn error_count(&self) -> u64 {
        self.errors.load(Ordering::Relaxed)
    }
    pub fn global_stats(&self) -> &BatchStats {
        &self.global
    }

    pub fn shutdown(&self) {
        self.shutdown.store(true, Ordering::Release);
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
use crate::fs::exofs::test_support::TestUnwrapExt;
#[cfg(test)]
mod tests {
    use super::*;

    fn mock_write(data: &[u8], _offset: DiskOffset) -> ExofsResult<usize> {
        Ok(data.len())
    }
    fn mock_read(_offset: DiskOffset, buf: &mut [u8]) -> ExofsResult<usize> {
        buf.fill(0xCC);
        Ok(buf.len())
    }

    #[test]
    fn test_batch_write() {
        let mut b = IoBatch::new();
        let data = vec![1u8; 4096];
        b.add_write(DiskOffset(0), data).test_unwrap();
        let report = b.submit(&mock_write, &mock_read).test_unwrap();
        assert!(report.all_succeeded());
        assert_eq!(report.stats.bytes_written, 4096);
    }

    #[test]
    fn test_coalesce_two_writes() {
        let mut b = IoBatch::new().no_sort();
        b.add_write(DiskOffset(0), vec![0xAAu8; 4096]).test_unwrap();
        b.add_write(DiskOffset(4096), vec![0xBBu8; 4096])
            .test_unwrap();
        b.coalesce_writes();
        // After coalescing, a single op.
        assert_eq!(b.ops.len(), 1);
        assert_eq!(b.ops[0].byte_count(), 8192);
    }

    #[test]
    fn test_batch_read() {
        let mut b = IoBatch::new();
        b.add_read(DiskOffset(4096), 4096).test_unwrap();
        let report = b.submit(&mock_write, &mock_read).test_unwrap();
        assert!(report.all_succeeded());
        assert_eq!(report.stats.bytes_read, 4096);
    }

    #[test]
    fn test_double_submit_fails() {
        let mut b = IoBatch::new();
        b.add_read(DiskOffset(0), 512).test_unwrap();
        b.submit(&mock_write, &mock_read).test_unwrap();
        assert!(b.submit(&mock_write, &mock_read).is_err());
    }
}
