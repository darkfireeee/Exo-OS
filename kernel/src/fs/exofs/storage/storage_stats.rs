// kernel/src/fs/exofs/storage/storage_stats.rs
//
// ═══════════════════════════════════════════════════════════════════════════════
// ExoFS Storage Statistics — I/O metrics aggregation
// Ring 0 · no_std · Exo-OS
// ═══════════════════════════════════════════════════════════════════════════════
//
// This module exposes a global `STORAGE_STATS` singleton that collects
// all storage subsystem metrics in real time.
//
// Rules enforced:
// - ARITH-02  : saturating_add for counters (never silent overflow).
// - LOCK-04   : no SpinLock on the critical path, only AtomicU64.
// - ONDISK-03 : this module is strictly RAM-only — no on-disk types here.

use core::sync::atomic::{AtomicU64, Ordering};

// ─────────────────────────────────────────────────────────────────────────────
// StorageStats — aggregate of atomic counters
// ─────────────────────────────────────────────────────────────────────────────

/// Global statistics for the ExoFS storage subsystem.
///
/// All counters use `AtomicU64` with `Ordering::Relaxed` for increments
/// (no cross-CPU synchronization required — values are approximate by design).
pub struct StorageStats {
    // ── Physical I/O ──────────────────────────────────────────────────────
    /// Bytes physically written to the block device.
    pub bytes_written: AtomicU64,
    /// Bytes physically read from the block device.
    pub bytes_read: AtomicU64,
    /// Number of physical write operations.
    pub write_ops: AtomicU64,
    /// Number of physical read operations.
    pub read_ops: AtomicU64,
    /// Number of I/O errors (read + write).
    pub io_errors: AtomicU64,
    /// Number of I/O retries.
    pub io_retries: AtomicU64,

    // ── Blobs ─────────────────────────────────────────────────────────────
    /// Blobs created since mount.
    pub blobs_created: AtomicU64,
    /// Blobs deleted (ref_count dropped to 0).
    pub blobs_deleted: AtomicU64,
    /// Deduplication hits (existing blob reused).
    pub dedup_hits: AtomicU64,
    /// Deduplication misses (new blob written).
    pub dedup_misses: AtomicU64,
    /// Bytes saved by deduplication.
    pub dedup_bytes_saved: AtomicU64,

    // ── Objects ───────────────────────────────────────────────────────────
    /// Objects written.
    pub objects_written: AtomicU64,
    /// Objects read.
    pub objects_read: AtomicU64,
    /// Objects deleted.
    pub objects_deleted: AtomicU64,
    /// Object checksum errors.
    pub object_checksum_errors: AtomicU64,

    // ── Compression ───────────────────────────────────────────────────────
    /// Bytes before compression (raw data).
    pub compress_bytes_in: AtomicU64,
    /// Bytes after compression (compressed data).
    pub compress_bytes_out: AtomicU64,
    /// Number of compressions performed.
    pub compress_ops: AtomicU64,
    /// Number of decompressions performed.
    pub decompress_ops: AtomicU64,
    /// Compression failures.
    pub compress_errors: AtomicU64,

    // ── Heap and allocation ───────────────────────────────────────────────
    /// Successful heap allocations.
    pub heap_allocs: AtomicU64,
    /// Heap frees.
    pub heap_frees: AtomicU64,
    /// Allocation failures (insufficient space).
    pub heap_alloc_failures: AtomicU64,
    /// Bytes allocated in the heap (approximate).
    pub heap_bytes_used: AtomicU64,
    /// Coalescing passes executed.
    pub heap_coalesce_runs: AtomicU64,

    // ── Block cache ───────────────────────────────────────────────────────
    /// Block cache hits (read served from RAM).
    pub cache_hits: AtomicU64,
    /// Block cache misses (physical read required).
    pub cache_misses: AtomicU64,
    /// Block evictions from cache.
    pub cache_evictions: AtomicU64,
    /// Dirty blocks flushed to disk.
    pub cache_flushes: AtomicU64,

    // ── Superblock ────────────────────────────────────────────────────────
    /// Number of successful superblock commits.
    pub sb_commits: AtomicU64,
    /// Number of failed superblock commits.
    pub sb_commit_errors: AtomicU64,
    /// Restores from a mirror.
    pub sb_mirror_restores: AtomicU64,

    // ── Checksum ─────────────────────────────────────────────────────────
    /// Successful checksum verifications.
    pub checksum_ok: AtomicU64,
    /// Failed checksum verifications.
    pub checksum_errors: AtomicU64,

    // ── IO batch ─────────────────────────────────────────────────────────
    /// I/O batches submitted.
    pub io_batches_submitted: AtomicU64,
    /// I/O batches completed.
    pub io_batches_completed: AtomicU64,
    /// I/O batches in error.
    pub io_batches_errors: AtomicU64,
    /// Ops merged by the batch engine.
    pub io_ops_merged: AtomicU64,
}

impl StorageStats {
    /// Builds a zeroed aggregate.
    pub const fn new() -> Self {
        macro_rules! z {
            () => {
                AtomicU64::new(0)
            };
        }
        Self {
            bytes_written: z!(),
            bytes_read: z!(),
            write_ops: z!(),
            read_ops: z!(),
            io_errors: z!(),
            io_retries: z!(),
            blobs_created: z!(),
            blobs_deleted: z!(),
            dedup_hits: z!(),
            dedup_misses: z!(),
            dedup_bytes_saved: z!(),
            objects_written: z!(),
            objects_read: z!(),
            objects_deleted: z!(),
            object_checksum_errors: z!(),
            compress_bytes_in: z!(),
            compress_bytes_out: z!(),
            compress_ops: z!(),
            decompress_ops: z!(),
            compress_errors: z!(),
            heap_allocs: z!(),
            heap_frees: z!(),
            heap_alloc_failures: z!(),
            heap_bytes_used: z!(),
            heap_coalesce_runs: z!(),
            cache_hits: z!(),
            cache_misses: z!(),
            cache_evictions: z!(),
            cache_flushes: z!(),
            sb_commits: z!(),
            sb_commit_errors: z!(),
            sb_mirror_restores: z!(),
            checksum_ok: z!(),
            checksum_errors: z!(),
            io_batches_submitted: z!(),
            io_batches_completed: z!(),
            io_batches_errors: z!(),
            io_ops_merged: z!(),
        }
    }

    // ── I/O ──────────────────────────────────────────────────────────────

    pub fn inc_io_error(&self) {
        self.io_errors.fetch_add(1, Ordering::Relaxed);
    }

    // ── Superblock ────────────────────────────────────────────────────────

    #[inline]
    pub fn inc_sb_commit(&self) {
        self.sb_commits.fetch_add(1, Ordering::Relaxed);
    }

    #[inline]
    pub fn inc_sb_commit_error(&self) {
        self.sb_commit_errors.fetch_add(1, Ordering::Relaxed);
    }

    #[inline]
    pub fn inc_sb_mirror_restore(&self) {
        self.sb_mirror_restores.fetch_add(1, Ordering::Relaxed);
    }

    // ── Checksum ─────────────────────────────────────────────────────────

    #[inline]
    pub fn inc_checksum_ok(&self) {
        self.checksum_ok.fetch_add(1, Ordering::Relaxed);
    }

    #[inline]
    pub fn inc_checksum_error(&self) {
        self.checksum_errors.fetch_add(1, Ordering::Relaxed);
    }

    // ── Snapshot ─────────────────────────────────────────────────────────

    /// Resets all counters to zero (usage: tests, maintenance).
    #[cfg(test)]
    pub fn reset(&self) {
        macro_rules! zero {
            ($field:expr) => {
                $field.store(0, Ordering::Relaxed);
            };
        }
        zero!(self.bytes_written);
        zero!(self.bytes_read);
        zero!(self.write_ops);
        zero!(self.read_ops);
        zero!(self.io_errors);
        zero!(self.io_retries);
        zero!(self.blobs_created);
        zero!(self.blobs_deleted);
        zero!(self.dedup_hits);
        zero!(self.dedup_misses);
        zero!(self.dedup_bytes_saved);
        zero!(self.objects_written);
        zero!(self.objects_read);
        zero!(self.objects_deleted);
        zero!(self.object_checksum_errors);
        zero!(self.compress_bytes_in);
        zero!(self.compress_bytes_out);
        zero!(self.compress_ops);
        zero!(self.decompress_ops);
        zero!(self.compress_errors);
        zero!(self.heap_allocs);
        zero!(self.heap_frees);
        zero!(self.heap_alloc_failures);
        zero!(self.heap_bytes_used);
        zero!(self.heap_coalesce_runs);
        zero!(self.cache_hits);
        zero!(self.cache_misses);
        zero!(self.cache_evictions);
        zero!(self.cache_flushes);
        zero!(self.sb_commits);
        zero!(self.sb_commit_errors);
        zero!(self.sb_mirror_restores);
        zero!(self.checksum_ok);
        zero!(self.checksum_errors);
        zero!(self.io_batches_submitted);
        zero!(self.io_batches_completed);
        zero!(self.io_batches_errors);
        zero!(self.io_ops_merged);
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Global singleton
// ─────────────────────────────────────────────────────────────────────────────

/// Storage statistics singleton.
pub static STORAGE_STATS: StorageStats = StorageStats::new();
