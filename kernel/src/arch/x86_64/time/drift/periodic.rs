// kernel/src/arch/x86_64/time/drift/periodic.rs
//
// ════════════════════════════════════════════════════════════════════════════════
// Periodic TSC drift recalibration thread
// ════════════════════════════════════════════════════════════════════════════════
//
// ## Role
//   Periodically measures TSC drift by comparing TSC and HPET (or PM Timer)
//   over a real time window, then corrects the frequency in KtimeState
//   via the PLL to avoid abrupt jumps.
//
// ## Periodicity
//   - Idle (CPU load < 20%) : every 30 seconds
//   - Normal                : every 10 seconds
//   - Heavy load (> 80%)    : every 5 seconds (greater thermal drift)
//
// ## Critical rules
//   RULE DRIFT-PREEMPT-01  : preempt_disable() BEFORE HPET+TSC measurement
//                            -> prevents thread from being preempted between the two reads
//   RULE DRIFT-CIRCULAR-01 : Do NOT call ktime_get_ns() here
//                            -> read HPET and TSC directly via low-level functions
//   RULE DRIFT-PLL-01      : correction <= ±500 ppm per cycle (via pll.rs)
//   RULE DRIFT-MONOTONE-01 : ns_anchor_new >= ns_anchor_old (check before write)
//
// ## Architecture
//   This module is called periodically from the tick handler (tick.rs).
//   It does NOT maintain a dedicated thread (too costly in Phase 2b).
//   Long term (Phase 4+): dedicated kthread with HLT/MWAIT in idle.
// ════════════════════════════════════════════════════════════════════════════════

use super::pll;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

// ── Periodicity constants ─────────────────────────────────────────────────────

/// Recalibration interval under normal conditions (ns).
const RECAL_INTERVAL_NORMAL_NS: u64 = 10_000_000_000; // 10 seconds

// ── Recalibration thread state ────────────────────────────────────────────────

struct DriftState {
    /// Timestamp (ktime ns) of last recalibration.
    last_recal_ns: AtomicU64,
    /// Current recalibration interval (adaptive).
    interval_ns: AtomicU64,
    /// Total number of recalibrations performed since boot.
    recal_count: AtomicU64,
    /// Number of failed recalibrations (HPET/PM Timer unavailable or out-of-range measurement).
    fail_count: AtomicU64,
    /// Current CPU load in permille (0–1000), updated by tick handler.
    cpu_load_permil: AtomicU32,
    /// `true` if recalibration in progress (guard against SMP re-entrancy).
    in_progress: AtomicBool,
    /// Number of times monotonicity had to be fixed (excessively aggressive PLL drift).
    monotone_fixes: AtomicU64,
    /// Last measured TSC frequency (before PLL).
    last_measured_hz: AtomicU64,
    /// Last applied TSC frequency (after PLL).
    last_applied_hz: AtomicU64,
}

impl DriftState {
    const fn new() -> Self {
        Self {
            last_recal_ns: AtomicU64::new(0),
            interval_ns: AtomicU64::new(RECAL_INTERVAL_NORMAL_NS),
            recal_count: AtomicU64::new(0),
            fail_count: AtomicU64::new(0),
            cpu_load_permil: AtomicU32::new(0),
            in_progress: AtomicBool::new(false),
            monotone_fixes: AtomicU64::new(0),
            last_measured_hz: AtomicU64::new(0),
            last_applied_hz: AtomicU64::new(0),
        }
    }
}

static DRIFT: DriftState = DriftState::new();

// ── Initialization ────────────────────────────────────────────────────────────

/// Initializes the drift correction module.
/// Called from `time_init()` after initial calibration.
pub fn drift_init(initial_hz: u64) {
    pll::pll_init(initial_hz);
    DRIFT.last_applied_hz.store(initial_hz, Ordering::Release);
}
