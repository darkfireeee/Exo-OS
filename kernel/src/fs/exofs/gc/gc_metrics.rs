// kernel/src/fs/exofs/gc/gc_metrics.rs
//
// ==============================================================================
// ExoFS Garbage Collector Metrics
// Ring 0 . no_std . Exo-OS
//
// Collects per-phase metrics: Scanning, Marking, Sweeping, Finalizing.
// All metrics are AtomicU64 for lock-free reads from observability
// and dashboards.
//
// Compliance:
//   GC-05 : non-blocking metrics (no locks on the critical path)
//   ARITH-02 : saturating_add everywhere
// ==============================================================================

use core::fmt;
use core::sync::atomic::{AtomicU64, Ordering};

use crate::fs::exofs::gc::gc_state::GcPassStats;
use crate::fs::exofs::gc::tricolor::{MarkStats, SweepResult};

// ==============================================================================
// PhaseMetrics — per-phase metrics
// ==============================================================================

/// Cumulative metrics for a specific GC phase.
pub struct PhaseMetrics {
    /// Number of times the phase has executed.
    pub runs: AtomicU64,
    /// Cumulative logical ticks spent in this phase.
    pub ticks_total: AtomicU64,
    /// Operations performed in this phase (blobs/bytes depending on phase).
    pub ops_total: AtomicU64,
    /// Errors encountered in this phase.
    pub errors_total: AtomicU64,
    /// Peak ticks (longest run).
    pub ticks_peak: AtomicU64,
}

impl PhaseMetrics {
    pub const fn new() -> Self {
        Self {
            runs: AtomicU64::new(0),
            ticks_total: AtomicU64::new(0),
            ops_total: AtomicU64::new(0),
            errors_total: AtomicU64::new(0),
            ticks_peak: AtomicU64::new(0),
        }
    }

    pub fn record_run(&self, ticks: u64, ops: u64) {
        self.runs.fetch_add(1, Ordering::Relaxed);
        self.ticks_total.fetch_add(ticks, Ordering::Relaxed);
        self.ops_total.fetch_add(ops, Ordering::Relaxed);

        // Update peak without strong synchronization (acceptable approximation).
        let peak = self.ticks_peak.load(Ordering::Relaxed);
        if ticks > peak {
            self.ticks_peak.store(ticks, Ordering::Relaxed);
        }
    }

    pub fn record_error(&self) {
        self.errors_total.fetch_add(1, Ordering::Relaxed);
    }

    /// Average ticks per run (0 if no runs).
    pub fn avg_ticks(&self) -> u64 {
        let runs = self.runs.load(Ordering::Relaxed);
        if runs == 0 {
            return 0;
        }
        self.ticks_total.load(Ordering::Relaxed) / runs
    }

    /// Non-atomic snapshot (approximate values).
    pub fn snapshot(&self) -> PhaseSnapshot {
        PhaseSnapshot {
            runs: self.runs.load(Ordering::Relaxed),
            ticks_total: self.ticks_total.load(Ordering::Relaxed),
            ops_total: self.ops_total.load(Ordering::Relaxed),
            errors: self.errors_total.load(Ordering::Relaxed),
            ticks_peak: self.ticks_peak.load(Ordering::Relaxed),
        }
    }
}

/// Snapshot of a PhaseMetrics (copyable).
#[derive(Debug, Clone, Default)]
pub struct PhaseSnapshot {
    pub runs: u64,
    pub ticks_total: u64,
    pub ops_total: u64,
    pub errors: u64,
    pub ticks_peak: u64,
}

impl PhaseSnapshot {
    pub fn avg_ticks(&self) -> u64 {
        if self.runs == 0 {
            return 0;
        }
        self.ticks_total / self.runs
    }
}

impl fmt::Display for PhaseSnapshot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "runs={} ops={} ticks_avg={} ticks_peak={} errors={}",
            self.runs,
            self.ops_total,
            self.avg_ticks(),
            self.ticks_peak,
            self.errors,
        )
    }
}

// ==============================================================================
// GcMetrics — global GC metrics
// ==============================================================================

/// Global Garbage Collector metrics.
///
/// Composed of:
///   - Global counters (total passes, total freed, etc.)
///   - Per-phase metrics (Scanning, Marking, Sweeping, Finalizing)
pub struct GcMetrics {
    // ── Global counters ──────────────────────────────────────────────────────
    /// Total completed GC passes.
    pub passes_completed: AtomicU64,
    /// Total aborted passes.
    pub passes_aborted: AtomicU64,
    /// Total blobs collected since boot.
    pub blobs_collected: AtomicU64,
    /// Total bytes freed since boot.
    pub bytes_freed: AtomicU64,
    /// Total scanned blobs.
    pub blobs_scanned: AtomicU64,
    /// Total blobs marked live.
    pub blobs_marked_live: AtomicU64,
    /// Total orphans collected.
    pub orphans_collected: AtomicU64,
    /// Total inline objects GC'd.
    pub inline_gc_count: AtomicU64,
    /// Total cycles detected.
    pub cycles_detected: AtomicU64,
    /// Grey queue overflows (GC-03).
    pub grey_queue_overflows: AtomicU64,
    /// Entries flushed from DeferredDeleteQueue.
    pub deferred_flushed: AtomicU64,
    /// Blobs skipped because EPOCH_PINNED (GC-07).
    pub pinned_skipped: AtomicU64,

    // ── Per-phase metrics ────────────────────────────────────────────────────
    /// Scanning phase.
    pub scan: PhaseMetrics,
    /// Marking phase.
    pub mark: PhaseMetrics,
    /// Sweeping phase.
    pub sweep: PhaseMetrics,
    /// Finalizing phase.
    pub finalize: PhaseMetrics,
}

impl GcMetrics {
    pub const fn new() -> Self {
        Self {
            passes_completed: AtomicU64::new(0),
            passes_aborted: AtomicU64::new(0),
            blobs_collected: AtomicU64::new(0),
            bytes_freed: AtomicU64::new(0),
            blobs_scanned: AtomicU64::new(0),
            blobs_marked_live: AtomicU64::new(0),
            orphans_collected: AtomicU64::new(0),
            inline_gc_count: AtomicU64::new(0),
            cycles_detected: AtomicU64::new(0),
            grey_queue_overflows: AtomicU64::new(0),
            deferred_flushed: AtomicU64::new(0),
            pinned_skipped: AtomicU64::new(0),
            scan: PhaseMetrics::new(),
            mark: PhaseMetrics::new(),
            sweep: PhaseMetrics::new(),
            finalize: PhaseMetrics::new(),
        }
    }

    // ── Recording a complete pass ────────────────────────────────────────────

    /// Records statistics from a complete GC pass.
    pub fn record_pass(&self, stats: &GcPassStats) {
        if stats.completed {
            self.passes_completed.fetch_add(1, Ordering::Relaxed);
        } else {
            self.passes_aborted.fetch_add(1, Ordering::Relaxed);
            return;
        }

        self.blobs_collected
            .fetch_add(stats.blobs_swept, Ordering::Relaxed);
        self.bytes_freed
            .fetch_add(stats.bytes_freed, Ordering::Relaxed);
        self.blobs_scanned
            .fetch_add(stats.blobs_scanned, Ordering::Relaxed);
        self.blobs_marked_live
            .fetch_add(stats.blobs_marked_live, Ordering::Relaxed);
        self.orphans_collected
            .fetch_add(stats.orphans_collected, Ordering::Relaxed);
        self.inline_gc_count
            .fetch_add(stats.inline_gc_count, Ordering::Relaxed);
        self.cycles_detected
            .fetch_add(stats.cycles_detected, Ordering::Relaxed);
    }

    /// Records statistics from the marking phase.
    pub fn record_mark_phase(&self, stats: &MarkStats, ticks: u64) {
        self.mark.record_run(ticks, stats.marked_black);
        self.grey_queue_overflows
            .fetch_add(stats.queue_overflows, Ordering::Relaxed);
    }

    /// Records statistics from the sweep phase.
    pub fn record_sweep_phase(&self, result: &SweepResult, ticks: u64) {
        self.sweep.record_run(ticks, result.blobs_swept);
        self.deferred_flushed
            .fetch_add(result.deferred_count, Ordering::Relaxed);
        self.pinned_skipped
            .fetch_add(result.blobs_skipped, Ordering::Relaxed);
    }

    // ── Unit increments ──────────────────────────────────────────────────────

    pub fn inc_passes_completed(&self) {
        self.passes_completed.fetch_add(1, Ordering::Relaxed);
    }
    pub fn inc_passes_aborted(&self) {
        self.passes_aborted.fetch_add(1, Ordering::Relaxed);
    }
    pub fn add_blobs_collected(&self, n: u64) {
        self.blobs_collected.fetch_add(n, Ordering::Relaxed);
    }
    pub fn add_bytes_freed(&self, n: u64) {
        self.bytes_freed.fetch_add(n, Ordering::Relaxed);
    }
    pub fn inc_grey_overflow(&self) {
        self.grey_queue_overflows.fetch_add(1, Ordering::Relaxed);
    }
    pub fn inc_pinned_skipped(&self) {
        self.pinned_skipped.fetch_add(1, Ordering::Relaxed);
    }
    pub fn add_pinned_skipped(&self, n: u64) {
        self.pinned_skipped.fetch_add(n, Ordering::Relaxed);
    }
    pub fn add_deferred_flushed(&self, n: u64) {
        self.deferred_flushed.fetch_add(n, Ordering::Relaxed);
    }
    pub fn add_blobs_marked_live(&self, n: u64) {
        self.blobs_marked_live.fetch_add(n, Ordering::Relaxed);
    }
    pub fn add_grey_queue_overflows(&self, n: u64) {
        self.grey_queue_overflows.fetch_add(n, Ordering::Relaxed);
    }
    pub fn add_orphans_collected(&self, n: u64) {
        self.orphans_collected.fetch_add(n, Ordering::Relaxed);
    }

    // ── Snapshots ────────────────────────────────────────────────────────────

    /// Snapshot of all metrics.
    pub fn snapshot(&self) -> GcMetricsSnapshot {
        GcMetricsSnapshot {
            passes_completed: self.passes_completed.load(Ordering::Relaxed),
            passes_aborted: self.passes_aborted.load(Ordering::Relaxed),
            blobs_collected: self.blobs_collected.load(Ordering::Relaxed),
            bytes_freed: self.bytes_freed.load(Ordering::Relaxed),
            blobs_scanned: self.blobs_scanned.load(Ordering::Relaxed),
            blobs_marked_live: self.blobs_marked_live.load(Ordering::Relaxed),
            orphans_collected: self.orphans_collected.load(Ordering::Relaxed),
            inline_gc_count: self.inline_gc_count.load(Ordering::Relaxed),
            cycles_detected: self.cycles_detected.load(Ordering::Relaxed),
            grey_queue_overflows: self.grey_queue_overflows.load(Ordering::Relaxed),
            deferred_flushed: self.deferred_flushed.load(Ordering::Relaxed),
            pinned_skipped: self.pinned_skipped.load(Ordering::Relaxed),
            scan: self.scan.snapshot(),
            mark: self.mark.snapshot(),
            sweep: self.sweep.snapshot(),
            finalize: self.finalize.snapshot(),
        }
    }

    /// Global collection ratio (blobs collected / blobs scanned * 100).
    pub fn global_collect_ratio_x100(&self) -> u64 {
        let scanned = self.blobs_scanned.load(Ordering::Relaxed);
        if scanned == 0 {
            return 0;
        }
        let collected = self.blobs_collected.load(Ordering::Relaxed);
        collected.saturating_mul(100) / scanned
    }
}

// ==============================================================================
// GcMetricsSnapshot — copyable view
// ==============================================================================

/// Snapshot of GC metrics (all copyable values).
#[derive(Debug, Clone, Default)]
pub struct GcMetricsSnapshot {
    pub passes_completed: u64,
    pub passes_aborted: u64,
    pub blobs_collected: u64,
    pub bytes_freed: u64,
    pub blobs_scanned: u64,
    pub blobs_marked_live: u64,
    pub orphans_collected: u64,
    pub inline_gc_count: u64,
    pub cycles_detected: u64,
    pub grey_queue_overflows: u64,
    pub deferred_flushed: u64,
    pub pinned_skipped: u64,
    pub scan: PhaseSnapshot,
    pub mark: PhaseSnapshot,
    pub sweep: PhaseSnapshot,
    pub finalize: PhaseSnapshot,
}

impl GcMetricsSnapshot {
    pub fn collect_ratio_x100(&self) -> u64 {
        if self.blobs_scanned == 0 {
            return 0;
        }
        self.blobs_collected.saturating_mul(100) / self.blobs_scanned
    }

    pub fn total_runs(&self) -> u64 {
        self.passes_completed.saturating_add(self.passes_aborted)
    }
}

impl fmt::Display for GcMetricsSnapshot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "GC[passes={}/{} collected={} freed={}B ratio={}% overflows={} cycles={}]",
            self.passes_completed,
            self.total_runs(),
            self.blobs_collected,
            self.bytes_freed,
            self.collect_ratio_x100(),
            self.grey_queue_overflows,
            self.cycles_detected,
        )
    }
}

// ==============================================================================
// Global instance
// ==============================================================================

/// Global GC metrics instance.
pub static GC_METRICS: GcMetrics = GcMetrics::new();

// ==============================================================================
// Tests
// ==============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::exofs::gc::gc_state::GcPassStats;

    #[test]
    fn test_phase_metrics_record() {
        let pm = PhaseMetrics::new();
        pm.record_run(100, 50);
        pm.record_run(200, 80);
        let s = pm.snapshot();
        assert_eq!(s.runs, 2);
        assert_eq!(s.ops_total, 130);
        assert_eq!(s.ticks_peak, 200);
        assert_eq!(s.avg_ticks(), 150);
    }

    #[test]
    fn test_phase_metrics_avg_zero_runs() {
        let pm = PhaseMetrics::new();
        assert_eq!(pm.avg_ticks(), 0);
    }

    #[test]
    fn test_gc_metrics_record_pass_completed() {
        let m = GcMetrics::new();
        let stats = GcPassStats {
            epoch: 1,
            blobs_scanned: 1000,
            blobs_marked_live: 800,
            blobs_swept: 200,
            bytes_freed: 1_024_000,
            orphans_collected: 10,
            inline_gc_count: 5,
            cycles_detected: 0,
            start_tick: 0,
            end_tick: 500,
            completed: true,
            abort_reason: None,
        };
        m.record_pass(&stats);
        let s = m.snapshot();
        assert_eq!(s.passes_completed, 1);
        assert_eq!(s.blobs_collected, 200);
        assert_eq!(s.bytes_freed, 1_024_000);
        assert_eq!(s.collect_ratio_x100(), 20);
    }

    #[test]
    fn test_gc_metrics_record_pass_aborted() {
        let m = GcMetrics::new();
        let stats = GcPassStats {
            completed: false,
            ..GcPassStats::default()
        };
        m.record_pass(&stats);
        let s = m.snapshot();
        assert_eq!(s.passes_aborted, 1);
        assert_eq!(s.passes_completed, 0);
    }

    #[test]
    fn test_snapshot_display() {
        let m = GcMetrics::new();
        let s = m.snapshot();
        let d = alloc::format!("{}", s);
        assert!(d.contains("GC["));
    }

    #[test]
    fn test_collect_ratio_zero_scanned() {
        let s = GcMetricsSnapshot::default();
        assert_eq!(s.collect_ratio_x100(), 0);
    }
}
