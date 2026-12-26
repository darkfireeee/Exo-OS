// kernel/src/arch/x86_64/time/drift/pll.rs
//
// ════════════════════════════════════════════════════════════════════════════════
// Software PLL — Smoothed correction of TSC drift
// ════════════════════════════════════════════════════════════════════════════════
//
// ## Problem
//   TSC fluctuates slightly with temperature, CPU load, and P-state transitions.
//   Abruptly applying a newly measured TSC frequency causes application time to jump
//   (forwards or backwards if correction is too large).
//
// ## Solution: Software PLL (Phase-Locked Loop)
//   Low-pass filter: fractional correction limited to ±500 ppm per cycle.
//   Progressive convergence over multiple cycles if drift is significant.
//   Formula: new_hz = current_hz + clamp(measured_hz - current_hz, -MAX_ADJ, +MAX_ADJ)
//
// ## Guarantees
//   RULE DRIFT-PLL-01      : maximum correction ±500 ppm per recalibration
//   RULE DRIFT-MONOTONE-01 : ktime never regresses after correction
//   RULE ARCH-TIME-04      : strict monotonicity guaranteed
//
// ## Temporal resolution after correction
//   At 3 GHz TSC: ±500 ppm = ±1.5 MHz -> ±0.5 ns/µs residual error
//   Complete convergence if drift <= 500 ppm: 1 recalibration cycle
//   Convergence if drift = 5000 ppm: 10 cycles * 30s = 5 minutes
// ════════════════════════════════════════════════════════════════════════════════

use core::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};

// ── PLL state ─────────────────────────────────────────────────────────────────

/// Internal state of the PLL loop.
struct PllState {
    /// Current reference frequency (Hz) — base for correction calculation.
    current_hz: AtomicU64,
    /// Accumulated phase error (in nano-ppm, signed) — PI controller integration.
    #[allow(dead_code)]
    phase_error_nppm: AtomicI64,
    /// Number of consecutive consistent measurements observed.
    #[allow(dead_code)]
    converge_count: AtomicU64,
    /// Sum of the N last measurements for moving average computation.
    measure_sum: AtomicU64,
    /// Number of measurements in moving average sum.
    measure_count: AtomicU64,
    /// Last adjustment applied (in Hz, signed via cast).
    last_adj_hz: AtomicI64,
    /// `true` if PLL is locked (drift < LOCK_THRESHOLD_PPM).
    locked: AtomicBool,
    /// Total count of corrections applied since boot.
    total_corrections: AtomicU64,
}

impl PllState {
    const fn new() -> Self {
        Self {
            current_hz: AtomicU64::new(3_000_000_000),
            phase_error_nppm: AtomicI64::new(0),
            converge_count: AtomicU64::new(0),
            measure_sum: AtomicU64::new(0),
            measure_count: AtomicU64::new(0),
            last_adj_hz: AtomicI64::new(0),
            locked: AtomicBool::new(false),
            total_corrections: AtomicU64::new(0),
        }
    }
}

static PLL: PllState = PllState::new();

/// Moving average window (last N measurements).
const MOVING_AVG_WINDOW: u64 = 5;

// ── Main API ──────────────────────────────────────────────────────────────────

/// Initializes the PLL with the frequency calibrated at boot.
///
/// Must be called from `time_init()` after initial calibration.
pub fn pll_init(initial_hz: u64) {
    PLL.current_hz.store(initial_hz, Ordering::Release);
    PLL.measure_sum
        .store(initial_hz * MOVING_AVG_WINDOW, Ordering::Relaxed);
    PLL.measure_count
        .store(MOVING_AVG_WINDOW, Ordering::Relaxed);
    PLL.locked.store(false, Ordering::Release);
}
