// kernel/src/fs/exofs/epoch/epoch_stats.rs
//
// ═══════════════════════════════════════════════════════════════════════════════
// Statistics counters specific to the epoch manager
// Ring 0 · no_std · Exo-OS
// ═══════════════════════════════════════════════════════════════════════════════

use core::sync::atomic::{AtomicU64, Ordering};

// =============================================================================
// recovery error counters (additions needed by other modules)
// =============================================================================

/// Specialized counters for boot epoch recovery errors (used by boot_recovery.rs).
pub struct EpochRecoveryStats {
    pub slot_io_errors: AtomicU64,
    pub checksum_errors: AtomicU64,
    pub slot_magic_errors: AtomicU64,
}

impl EpochRecoveryStats {
    const fn new() -> Self {
        macro_rules! z {
            () => {
                AtomicU64::new(0)
            };
        }
        Self {
            slot_io_errors: z!(),
            checksum_errors: z!(),
            slot_magic_errors: z!(),
        }
    }
    #[inline]
    pub fn inc_slot_io_errors(&self) {
        self.slot_io_errors.fetch_add(1, Ordering::Relaxed);
    }
    #[inline]
    pub fn inc_checksum_errors(&self) {
        self.checksum_errors.fetch_add(1, Ordering::Relaxed);
    }
    #[inline]
    pub fn inc_slot_magic_errors(&self) {
        self.slot_magic_errors.fetch_add(1, Ordering::Relaxed);
    }
}

// =============================================================================
// Commit latency histogram (logarithmic buckets)
// =============================================================================

/// Number of buckets in the latency histogram.
const LATENCY_BUCKETS: usize = 16;

/// Upper bounds of buckets (in TSC cycles). Last = overflow.
/// Buckets: < 1K, < 2K, < 4K, ..., < 32M, overflow.
const LATENCY_BOUNDS_CYCLES: [u64; LATENCY_BUCKETS - 1] = [
    1_000, 2_000, 4_000, 8_000, 16_000, 32_000, 64_000, 128_000, 256_000, 512_000, 1_000_000,
    2_000_000, 4_000_000, 8_000_000, 16_000_000,
];

/// Epoch commit latency histogram (in TSC cycles).
pub struct LatencyHistogram {
    /// Counter per bucket.
    buckets: [AtomicU64; LATENCY_BUCKETS],
    /// Total accumulated cycles.
    total_cycles: AtomicU64,
    /// Number of recorded samples.
    count: AtomicU64,
    /// Minimum observed.
    min_cycles: AtomicU64,
    /// Maximum observed.
    max_cycles: AtomicU64,
}

impl LatencyHistogram {
    const fn new() -> Self {
        macro_rules! z {
            () => {
                AtomicU64::new(0)
            };
        }
        LatencyHistogram {
            buckets: [
                z!(),
                z!(),
                z!(),
                z!(),
                z!(),
                z!(),
                z!(),
                z!(),
                z!(),
                z!(),
                z!(),
                z!(),
                z!(),
                z!(),
                z!(),
                z!(),
            ],
            total_cycles: z!(),
            count: z!(),
            min_cycles: AtomicU64::new(u64::MAX),
            max_cycles: z!(),
        }
    }

    /// Records a latency measurement (in TSC cycles).
    pub fn record(&self, cycles: u64) {
        // Bucket selection.
        let bidx = LATENCY_BOUNDS_CYCLES
            .iter()
            .position(|&bound| cycles < bound)
            .unwrap_or(LATENCY_BUCKETS - 1);
        self.buckets[bidx].fetch_add(1, Ordering::Relaxed);
        self.total_cycles.fetch_add(cycles, Ordering::Relaxed);
        self.count.fetch_add(1, Ordering::Relaxed);
        // Min update (compare_exchange loop).
        let _ = self
            .min_cycles
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |old| {
                if cycles < old {
                    Some(cycles)
                } else {
                    None
                }
            });
        // Max update.
        let _ = self
            .max_cycles
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |old| {
                if cycles > old {
                    Some(cycles)
                } else {
                    None
                }
            });
    }
}

// =============================================================================
// EpochStats — main epoch manager counters
// =============================================================================

/// Atomic counters of the epoch manager.
///
/// RULE: all counters are AtomicU64 — never inside an on-disk struct.
pub struct EpochStats {
    // ── Commits ──────────────────────────────────────────────────────────────
    /// Number of successfully committed epochs.
    pub commits_ok: AtomicU64,
    /// Number of aborted epochs (I/O error or lock contention).
    pub commits_aborted: AtomicU64,
    /// Number of early forced commits (EpochRoot > EPOCH_MAX_OBJECTS).
    pub forced_commits: AtomicU64,
    /// Commits that had a partial write (missing barrier — CRITICAL).
    pub partial_commits: AtomicU64,

    // ── NVMe Barriers ─────────────────────────────────────────────────────
    /// Phase 1 barriers (after payload).
    pub barriers_data: AtomicU64,
    /// Phase 2 barriers (after EpochRoot).
    pub barriers_root: AtomicU64,
    /// Phase 3 barriers (after EpochRecord).
    pub barriers_record: AtomicU64,
    /// Failed barriers (sum across all 3 phases).
    pub barrier_failures: AtomicU64,

    // ── Objects ───────────────────────────────────────────────────────────
    /// Total modified objects committed.
    pub objects_committed: AtomicU64,
    /// Total deleted objects committed.
    pub objects_deleted: AtomicU64,
    /// Total created objects committed.
    pub objects_created: AtomicU64,

    // ── EpochRoot ─────────────────────────────────────────────────────────
    /// Chained EpochRoot pages (multi-page case).
    pub chained_root_pages: AtomicU64,
    /// EpochRoots with deletions (has_deletions).
    pub roots_with_deletions: AtomicU64,
    /// EpochRoot pages whose verification failed.
    pub root_page_errors: AtomicU64,

    // ── Recovery ─────────────────────────────────────────────────────────
    /// Recovery counters (reused from EpochRecoveryStats).
    pub recovery: EpochRecoveryStats,

    // ── Pins ──────────────────────────────────────────────────────────────
    /// Peak simultaneous pins.
    pub pin_max_concurrent: AtomicU64,
    /// Total pins acquired.
    pub pins_acquired: AtomicU64,
    /// Pin acquisition failures (TooManyPins).
    pub pins_failed: AtomicU64,

    // ── Snapshots ─────────────────────────────────────────────────────────
    /// Snapshots created.
    pub snapshots_created: AtomicU64,
    /// Snapshots deleted.
    pub snapshots_deleted: AtomicU64,

    // ── Writeback ─────────────────────────────────────────────────────────
    /// Writeback flushes triggered by timer.
    pub writeback_timer_flushes: AtomicU64,
    /// Writeback flushes triggered by memory pressure.
    pub writeback_pressure_flushes: AtomicU64,
    /// Writeback flushes triggered by full EpochRoot.
    pub writeback_full_flushes: AtomicU64,

    // ── GC ───────────────────────────────────────────────────────────────
    /// Epochs collected by GC.
    pub gc_epochs_collected: AtomicU64,
    /// Objects freed by GC.
    pub gc_objects_freed: AtomicU64,
    /// Triggered GC cycles.
    pub gc_cycles: AtomicU64,

    // ── Latency histogram ─────────────────────────────────────────────────
    /// Commit latency histogram (TSC cycles).
    pub commit_latency: LatencyHistogram,
}

impl EpochStats {
    pub const fn new() -> Self {
        macro_rules! z {
            () => {
                AtomicU64::new(0)
            };
        }
        EpochStats {
            commits_ok: z!(),
            commits_aborted: z!(),
            forced_commits: z!(),
            partial_commits: z!(),
            barriers_data: z!(),
            barriers_root: z!(),
            barriers_record: z!(),
            barrier_failures: z!(),
            objects_committed: z!(),
            objects_deleted: z!(),
            objects_created: z!(),
            chained_root_pages: z!(),
            roots_with_deletions: z!(),
            root_page_errors: z!(),
            recovery: EpochRecoveryStats::new(),
            pin_max_concurrent: z!(),
            pins_acquired: z!(),
            pins_failed: z!(),
            snapshots_created: z!(),
            snapshots_deleted: z!(),
            writeback_timer_flushes: z!(),
            writeback_pressure_flushes: z!(),
            writeback_full_flushes: z!(),
            gc_epochs_collected: z!(),
            gc_objects_freed: z!(),
            gc_cycles: z!(),
            commit_latency: LatencyHistogram::new(),
        }
    }

    // ── Increments commits ─────────────────────────────────────────────────
    #[inline]
    pub fn inc_commits_ok(&self) {
        self.commits_ok.fetch_add(1, Ordering::Relaxed);
    }
    #[inline]
    pub fn inc_commits_aborted(&self) {
        self.commits_aborted.fetch_add(1, Ordering::Relaxed);
    }
    #[inline]
    pub fn inc_partial_commits(&self) {
        self.partial_commits.fetch_add(1, Ordering::Relaxed);
    }

    // ── Barrier increments ─────────────────────────────────────────────────
    #[inline]
    pub fn inc_barriers_data(&self) {
        self.barriers_data.fetch_add(1, Ordering::Relaxed);
    }
    #[inline]
    pub fn inc_barriers_root(&self) {
        self.barriers_root.fetch_add(1, Ordering::Relaxed);
    }
    #[inline]
    pub fn inc_barriers_record(&self) {
        self.barriers_record.fetch_add(1, Ordering::Relaxed);
    }
    #[inline]
    pub fn inc_barrier_failures(&self) {
        self.barrier_failures.fetch_add(1, Ordering::Relaxed);
    }

    // ── Object increments ──────────────────────────────────────────────────
    #[inline]
    pub fn add_objects_committed(&self, n: u64) {
        self.objects_committed.fetch_add(n, Ordering::Relaxed);
    }

    // ── Increments EpochRoot ───────────────────────────────────────────────
    #[inline]
    pub fn inc_chained_root_pages(&self) {
        self.chained_root_pages.fetch_add(1, Ordering::Relaxed);
    }
    #[inline]
    pub fn inc_roots_with_deletions(&self) {
        self.roots_with_deletions.fetch_add(1, Ordering::Relaxed);
    }

    // ── Increments recovery ────────────────────────────────────────────────
    #[inline]
    pub fn inc_recovery_slot_io_errors(&self) {
        self.recovery.inc_slot_io_errors();
    }
    #[inline]
    pub fn inc_recovery_checksum_errors(&self) {
        self.recovery.inc_checksum_errors();
    }
    #[inline]
    pub fn inc_recovery_slot_magic_errors(&self) {
        self.recovery.inc_slot_magic_errors();
    }

    // ── Latency ───────────────────────────────────────────────────────────
    #[inline]
    pub fn record_commit_cycles(&self, cycles: u64) {
        self.commit_latency.record(cycles);
    }
}

// =============================================================================
// Global singleton
// =============================================================================

/// Global statistics singleton for the epoch manager.
///
/// Usage: `EPOCH_STATS.inc_commits_ok();`
pub static EPOCH_STATS: EpochStats = EpochStats::new();
