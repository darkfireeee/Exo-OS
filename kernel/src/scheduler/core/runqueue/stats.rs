//! Counts of one queue.

use core::sync::atomic::{AtomicU32, AtomicU64};

// ─────────────────────────────────────────────────────────────────────────────
// PerCpuRunQueue — aggregation of 3 queues for 1 CPU
// ─────────────────────────────────────────────────────────────────────────────

/// Run queue statistics (instrumentation).
#[repr(C)]
pub struct RunQueueStats {
    /// Total calls to pick_next_task().
    pub picks_total: AtomicU64,
    /// pick_next calls returning RT.
    pub picks_rt: AtomicU64,
    /// pick_next calls returning CFS.
    pub picks_cfs: AtomicU64,
    /// pick_next calls returning Deadline.
    pub picks_dl: AtomicU64,
    /// pick_next calls returning idle.
    pub picks_idle: AtomicU64,
    /// Number of runnable threads (snapshot).
    pub nr_running: AtomicU32,
    /// Normalized load * 1024 (load average).
    pub load_avg: AtomicU64,
    /// Timestamp of last SMP rebalancing (ns).
    pub last_balance_ns: AtomicU64,
}

impl RunQueueStats {
    pub(super) const fn new() -> Self {
        Self {
            picks_total: AtomicU64::new(0),
            picks_rt: AtomicU64::new(0),
            picks_cfs: AtomicU64::new(0),
            picks_dl: AtomicU64::new(0),
            picks_idle: AtomicU64::new(0),
            nr_running: AtomicU32::new(0),
            load_avg: AtomicU64::new(0),
            last_balance_ns: AtomicU64::new(0),
        }
    }
}
