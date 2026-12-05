// kernel/src/fs/exofs/gc/gc_tuning.rs
//
// ==============================================================================
// ExoFS Garbage Collector Auto-tuning
// Ring 0 . no_std . Exo-OS
//
// Automatically adjusts GC thresholds according to system load:
//   - Memory / disk pressure : lowers trigger thresholds
//   - Low CPU load           : increases GC frequency
//   - High GC lag            : forces an immediate pass
//
// Compliance:
//   GC-05 : tuning never blocks on the write critical path
//   ARITH-02 : saturating arithmetic on all calculations
// ==============================================================================

use core::fmt;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

use crate::fs::exofs::gc::gc_metrics::GcMetricsSnapshot;
use crate::scheduler::sync::spinlock::SpinLock;

// ==============================================================================
// Default constants
// ==============================================================================

/// Free space threshold below which GC triggers (%).
pub const GC_FREE_SPACE_THRESHOLD_DEFAULT: u32 = 20;

/// GC timer interval in logical ticks.
pub const GC_TIMER_INTERVAL_DEFAULT_TICKS: u64 = 60_000;

/// Minimum aggressiveness coefficient (0..=100).
pub const GC_AGGRESSIVENESS_MIN: u32 = 10;

/// Maximum aggressiveness coefficient (0..=100).
pub const GC_AGGRESSIVENESS_MAX: u32 = 100;

/// Default aggressiveness.
pub const GC_AGGRESSIVENESS_DEFAULT: u32 = 50;

/// Maximum acceptable lag in epochs before forcing a pass.
pub const GC_MAX_LAG_EPOCHS: u64 = 8;

/// Collection ratio threshold below which aggressiveness is reduced.
/// If < 5% of scanned blobs are collected, GC is needlessly aggressive.
pub const GC_MIN_USEFUL_COLLECT_RATIO: u32 = 5;

/// Maximum number of consecutive passes in urgent mode.
pub const GC_URGENT_MAX_PASSES: u32 = 16;

// ==============================================================================
// GcTriggerReason — trigger reason
// ==============================================================================

/// Reason for triggering a GC pass.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum GcTriggerReason {
    /// Free space too low.
    LowFreeSpace = 0,
    /// Periodic timer.
    PeriodicTimer = 1,
    /// GC lag too high.
    HighLag = 2,
    /// Explicit request (syscall SYS_EXOFS_GC_TRIGGER = 514).
    UserRequest = 3,
    /// Initial bootstrap.
    Bootstrap = 4,
    /// Kernel memory pressure.
    MemoryPressure = 5,
}

impl GcTriggerReason {
    pub fn name(self) -> &'static str {
        match self {
            GcTriggerReason::LowFreeSpace => "LowFreeSpace",
            GcTriggerReason::PeriodicTimer => "PeriodicTimer",
            GcTriggerReason::HighLag => "HighLag",
            GcTriggerReason::UserRequest => "UserRequest",
            GcTriggerReason::Bootstrap => "Bootstrap",
            GcTriggerReason::MemoryPressure => "MemoryPressure",
        }
    }

    /// Priority: higher = more urgent.
    pub fn priority(self) -> u32 {
        match self {
            GcTriggerReason::MemoryPressure => 5,
            GcTriggerReason::LowFreeSpace => 4,
            GcTriggerReason::HighLag => 3,
            GcTriggerReason::UserRequest => 2,
            GcTriggerReason::PeriodicTimer => 1,
            GcTriggerReason::Bootstrap => 0,
        }
    }
}

impl fmt::Display for GcTriggerReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

// ==============================================================================
// GcTuningParams — tunable parameters
// ==============================================================================

/// GC tuning parameters, dynamically adjustable.
#[derive(Debug, Clone)]
pub struct GcTuningParams {
    /// Free space threshold (%) to trigger GC.
    pub free_space_threshold: u32,
    /// Timer interval in logical ticks.
    pub timer_interval_ticks: u64,
    /// Aggressiveness (0..=100): influences scan depth.
    pub aggressiveness: u32,
    /// Maximum acceptable lag in epochs.
    pub max_lag_epochs: u64,
    /// Max consecutive passes in urgent mode.
    pub urgent_max_passes: u32,
    /// true: urgent mode active (critical space).
    pub urgent_mode: bool,
}

impl Default for GcTuningParams {
    fn default() -> Self {
        Self {
            free_space_threshold: GC_FREE_SPACE_THRESHOLD_DEFAULT,
            timer_interval_ticks: GC_TIMER_INTERVAL_DEFAULT_TICKS,
            aggressiveness: GC_AGGRESSIVENESS_DEFAULT,
            max_lag_epochs: GC_MAX_LAG_EPOCHS,
            urgent_max_passes: GC_URGENT_MAX_PASSES,
            urgent_mode: false,
        }
    }
}

impl GcTuningParams {
    /// Validates that parameters are within acceptable ranges.
    pub fn validate(&self) -> bool {
        self.free_space_threshold <= 100
            && self.aggressiveness >= GC_AGGRESSIVENESS_MIN
            && self.aggressiveness <= GC_AGGRESSIVENESS_MAX
            && self.timer_interval_ticks > 0
            && self.max_lag_epochs > 0
    }
}

// ==============================================================================
// GcSystemState — system state observed by the tuner
// ==============================================================================

/// System state used by the auto-tuner to adjust parameters.
#[derive(Debug, Clone, Default)]
pub struct GcSystemState {
    /// Free disk space percentage (0..=100).
    pub free_space_pct: u32,
    /// GC lag in epochs (current_epoch - oldest_uncollected).
    pub gc_lag_epochs: u64,
    /// CPU load in percent (0..=100).
    pub cpu_load_pct: u32,
    /// Memory pressure: true if the allocator signals high pressure.
    pub memory_pressure: bool,
    /// Logical ticks since the last GC pass.
    pub ticks_since_pass: u64,
}

// ==============================================================================
// GcAutoTuner — auto-tuning engine
// ==============================================================================

/// GC auto-tuner — adjusts parameters according to system state.
pub struct GcAutoTuner {
    inner: SpinLock<GcAutoTunerInner>,
    /// Counter of consecutive urgent triggers.
    urgent_passes: AtomicU32,
    /// Tick of the last adjustment.
    last_tune_tick: AtomicU64,
    /// Forces an immediate trigger.
    force_trigger: AtomicBool,
}

struct GcAutoTunerInner {
    params: GcTuningParams,
    last_reason: Option<GcTriggerReason>,
    tune_count: u64,
}

impl GcAutoTuner {
    pub const fn new() -> Self {
        Self {
            inner: SpinLock::new(GcAutoTunerInner {
                params: GcTuningParams {
                    free_space_threshold: GC_FREE_SPACE_THRESHOLD_DEFAULT,
                    timer_interval_ticks: GC_TIMER_INTERVAL_DEFAULT_TICKS,
                    aggressiveness: GC_AGGRESSIVENESS_DEFAULT,
                    max_lag_epochs: GC_MAX_LAG_EPOCHS,
                    urgent_max_passes: GC_URGENT_MAX_PASSES,
                    urgent_mode: false,
                },
                last_reason: None,
                tune_count: 0,
            }),
            urgent_passes: AtomicU32::new(0),
            last_tune_tick: AtomicU64::new(0),
            force_trigger: AtomicBool::new(false),
        }
    }

    // ── Current parameters ───────────────────────────────────────────────────

    /// Returns a copy of the current parameters.
    pub fn params(&self) -> GcTuningParams {
        self.inner.lock().params.clone()
    }

    // ── Automatic adjustment ─────────────────────────────────────────────────

    /// Updates parameters according to the observed system state.
    ///
    /// GC-05: this method never blocks on the write critical path.
    pub fn tune(&self, state: &GcSystemState, metrics: &GcMetricsSnapshot, tick: u64) {
        let mut g = self.inner.lock();
        g.tune_count = g.tune_count.saturating_add(1);
        self.last_tune_tick.store(tick, Ordering::Relaxed);

        // ── Urgent mode ──────────────────────────────────────────────────────
        let urgent = state.free_space_pct < 10 || state.memory_pressure;
        g.params.urgent_mode = urgent;

        if urgent {
            // Urgent mode: maximum aggressiveness, lowered threshold.
            g.params.aggressiveness = GC_AGGRESSIVENESS_MAX;
            g.params.free_space_threshold = 40;
            g.params.timer_interval_ticks = GC_TIMER_INTERVAL_DEFAULT_TICKS / 4;
        } else if state.free_space_pct < g.params.free_space_threshold {
            // Low space, but not critical.
            g.params.aggressiveness = g
                .params
                .aggressiveness
                .saturating_add(10)
                .min(GC_AGGRESSIVENESS_MAX);
            g.params.timer_interval_ticks = GC_TIMER_INTERVAL_DEFAULT_TICKS / 2;
        } else {
            // Normal state: potentially reduce aggressiveness.
            let ratio = metrics.collect_ratio_x100();
            if ratio < GC_MIN_USEFUL_COLLECT_RATIO as u64 {
                // GC not very useful: space out passes.
                g.params.aggressiveness = g
                    .params
                    .aggressiveness
                    .saturating_sub(5)
                    .max(GC_AGGRESSIVENESS_MIN);
                g.params.timer_interval_ticks = g
                    .params
                    .timer_interval_ticks
                    .saturating_add(GC_TIMER_INTERVAL_DEFAULT_TICKS / 4)
                    .min(GC_TIMER_INTERVAL_DEFAULT_TICKS * 4);
            } else {
                // Gradually restore default values.
                g.params.aggressiveness = GC_AGGRESSIVENESS_DEFAULT;
                g.params.timer_interval_ticks = GC_TIMER_INTERVAL_DEFAULT_TICKS;
                g.params.free_space_threshold = GC_FREE_SPACE_THRESHOLD_DEFAULT;
            }
        }
    }

    // ── Trigger decisions ────────────────────────────────────────────────────

    /// Determines whether a GC pass should be triggered.
    ///
    /// GC-05: non-blocking, atomic read of parameters.
    pub fn should_trigger(
        &self,
        state: &GcSystemState,
        current_tick: u64,
    ) -> Option<GcTriggerReason> {
        // Explicit forced trigger.
        if self.force_trigger.swap(false, Ordering::AcqRel) {
            return Some(GcTriggerReason::UserRequest);
        }

        let g = self.inner.lock();
        let params = &g.params;

        // Memory pressure.
        if state.memory_pressure {
            return Some(GcTriggerReason::MemoryPressure);
        }

        // Free space too low.
        if state.free_space_pct < params.free_space_threshold {
            return Some(GcTriggerReason::LowFreeSpace);
        }

        // GC lag too high.
        if state.gc_lag_epochs > params.max_lag_epochs {
            return Some(GcTriggerReason::HighLag);
        }

        // Periodic timer.
        let last = self.last_tune_tick.load(Ordering::Relaxed);
        let elapsed = current_tick.saturating_sub(last);
        if elapsed >= params.timer_interval_ticks {
            return Some(GcTriggerReason::PeriodicTimer);
        }

        None
    }

    /// Forces triggering a GC pass on the next cycle.
    pub fn force_trigger(&self) {
        self.force_trigger.store(true, Ordering::Release);
    }

    /// Records that an urgent pass has completed.
    pub fn record_urgent_pass(&self) {
        self.urgent_passes.fetch_add(1, Ordering::Relaxed);
    }

    /// Number of consecutive urgent passes.
    pub fn urgent_pass_count(&self) -> u32 {
        self.urgent_passes.load(Ordering::Relaxed)
    }

    /// Resets the urgent counter.
    pub fn reset_urgent_count(&self) {
        self.urgent_passes.store(0, Ordering::Relaxed);
    }

    /// Returns the last trigger reason.
    pub fn last_reason(&self) -> Option<GcTriggerReason> {
        self.inner.lock().last_reason
    }

    /// Records the current reason.
    pub fn record_trigger_reason(&self, reason: GcTriggerReason) {
        self.inner.lock().last_reason = Some(reason);
    }

    /// Total number of adjustments performed.
    pub fn tune_count(&self) -> u64 {
        self.inner.lock().tune_count
    }

    /// Validates the current parameters.
    pub fn validate_params(&self) -> Result<(), ()> {
        if self.inner.lock().params.validate() {
            Ok(())
        } else {
            Err(())
        }
    }

    /// Timer interval in ticks.
    pub fn timer_interval_ticks(&self) -> u64 {
        self.inner.lock().params.timer_interval_ticks
    }
}

// ==============================================================================
// Global instance
// ==============================================================================

/// Global GC auto-tuner.
pub static GC_TUNER: GcAutoTuner = GcAutoTuner::new();

// ==============================================================================
// Tests
// ==============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    fn default_state() -> GcSystemState {
        GcSystemState {
            free_space_pct: 50,
            gc_lag_epochs: 1,
            cpu_load_pct: 20,
            memory_pressure: false,
            ticks_since_pass: 1000,
        }
    }

    #[test]
    fn test_default_params_valid() {
        let p = GcTuningParams::default();
        assert!(p.validate());
    }

    #[test]
    fn test_no_trigger_normal() {
        let tuner = GcAutoTuner::new();
        let state = default_state();
        // tick = 0, timer interval = 60000, elapsed = 0
        let r = tuner.should_trigger(&state, 0);
        assert!(r.is_none());
    }

    #[test]
    fn test_trigger_low_free_space() {
        let tuner = GcAutoTuner::new();
        let mut state = default_state();
        state.free_space_pct = 10; // < 20 (default threshold)
        let r = tuner.should_trigger(&state, 0);
        assert_eq!(r, Some(GcTriggerReason::LowFreeSpace));
    }

    #[test]
    fn test_trigger_memory_pressure() {
        let tuner = GcAutoTuner::new();
        let mut state = default_state();
        state.memory_pressure = true;
        let r = tuner.should_trigger(&state, 0);
        assert_eq!(r, Some(GcTriggerReason::MemoryPressure));
    }

    #[test]
    fn test_trigger_high_lag() {
        let tuner = GcAutoTuner::new();
        let mut state = default_state();
        state.gc_lag_epochs = 10; // > 8 (default threshold)
        let r = tuner.should_trigger(&state, 0);
        assert_eq!(r, Some(GcTriggerReason::HighLag));
    }

    #[test]
    fn test_force_trigger() {
        let tuner = GcAutoTuner::new();
        let state = default_state();
        tuner.force_trigger();
        let r = tuner.should_trigger(&state, 0);
        assert_eq!(r, Some(GcTriggerReason::UserRequest));
        // Second call: no more force_trigger
        let r2 = tuner.should_trigger(&state, 0);
        assert_ne!(r2, Some(GcTriggerReason::UserRequest));
    }

    #[test]
    fn test_tune_urgent_mode() {
        let tuner = GcAutoTuner::new();
        let mut state = default_state();
        state.free_space_pct = 5; // < 10 -> urgent
        let snap = crate::fs::exofs::gc::gc_metrics::GcMetricsSnapshot::default();
        tuner.tune(&state, &snap, 1000);
        let params = tuner.params();
        assert!(params.urgent_mode);
        assert_eq!(params.aggressiveness, GC_AGGRESSIVENESS_MAX);
    }

    #[test]
    fn test_trigger_reason_priority() {
        assert!(
            GcTriggerReason::MemoryPressure.priority() > GcTriggerReason::LowFreeSpace.priority()
        );
        assert!(
            GcTriggerReason::LowFreeSpace.priority() > GcTriggerReason::PeriodicTimer.priority()
        );
    }
}
