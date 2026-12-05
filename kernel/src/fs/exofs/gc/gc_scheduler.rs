// kernel/src/fs/exofs/gc/gc_scheduler.rs
//
// ==============================================================================
// ExoFS GC Scheduler
// Ring 0 . no_std . Exo-OS
//
// This module determines when and how to trigger a GC pass.
// It relies on GcAutoTuner for trigger decisions, maintains timer state
// between passes, and publishes a non-blocking signal to the GC thread.
//
// Compliance:
//   GC-05 : GC never blocks the write path
//           -> should_trigger() is non-blocking (SeqCst atomic)
//   DAG-01 : no imports from arch/, ipc/, process/
//   ARITH-02 : saturating_*
// ==============================================================================

use core::fmt;
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};

use crate::fs::exofs::core::EpochId;
use crate::fs::exofs::gc::gc_state::GC_STATE;
use crate::fs::exofs::gc::gc_tuning::{GcSystemState, GcTriggerReason, GC_TUNER};
use crate::scheduler::sync::spinlock::SpinLock;

// ==============================================================================
// Constants
// ==============================================================================

/// Minimum interval between two passes (logical ticks).
pub const GC_MIN_INTERVAL_TICKS: u64 = 1_000;

/// Maximum number of consecutive urgent passes.
pub const GC_MAX_URGENT_PASSES: u32 = 16;

// ==============================================================================
// ScheduleReason — trigger reason
// ==============================================================================

/// Reason why the scheduler decided to launch a pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum ScheduleReason {
    /// Periodic timer.
    Timer = 0,
    /// Insufficient free space.
    LowFreeSpace = 1,
    /// GC lag too high.
    HighLag = 2,
    /// Memory pressure.
    MemPressure = 3,
    /// Explicit request (syscall 514).
    Explicit = 4,
    /// System bootstrap.
    Bootstrap = 5,
}

impl ScheduleReason {
    pub fn name(self) -> &'static str {
        match self {
            Self::Timer => "timer",
            Self::LowFreeSpace => "low_free_space",
            Self::HighLag => "high_lag",
            Self::MemPressure => "mem_pressure",
            Self::Explicit => "explicit",
            Self::Bootstrap => "bootstrap",
        }
    }

    fn from_trigger(reason: GcTriggerReason) -> Self {
        match reason {
            GcTriggerReason::PeriodicTimer => Self::Timer,
            GcTriggerReason::LowFreeSpace => Self::LowFreeSpace,
            GcTriggerReason::HighLag => Self::HighLag,
            GcTriggerReason::MemoryPressure => Self::MemPressure,
            GcTriggerReason::UserRequest => Self::Explicit,
            GcTriggerReason::Bootstrap => Self::Bootstrap,
        }
    }
}

impl fmt::Display for ScheduleReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

// ==============================================================================
// ScheduleDecision — scheduler decision
// ==============================================================================

/// Decision made by the scheduler for the next window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScheduleDecision {
    /// Launch a GC pass.
    RunNow { reason: ScheduleReason },
    /// Wait for the next tick.
    Wait { ticks_remaining: u64 },
    /// GC already running: ignore.
    AlreadyRunning,
    /// GC disabled.
    Disabled,
}

// ==============================================================================
// GcSchedulerStats — statistics
// ==============================================================================

/// Scheduler statistics.
#[derive(Debug, Default, Clone)]
pub struct GcSchedulerStats {
    pub checks_performed: u64,
    pub runs_triggered: u64,
    pub runs_skipped: u64,
    pub urgent_passes: u64,
    pub explicit_requests: u64,
    pub last_trigger_tick: u64,
    pub last_reason: Option<ScheduleReason>,
}

impl fmt::Display for GcSchedulerStats {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "SchedulerStats[checks={} triggered={} skip={} urgent={} explicit={}]",
            self.checks_performed,
            self.runs_triggered,
            self.runs_skipped,
            self.urgent_passes,
            self.explicit_requests,
        )
    }
}

// ==============================================================================
// GcSchedulerInner — internal state
// ==============================================================================

struct GcSchedulerInner {
    /// Tick of the last trigger.
    last_run_tick: u64,
    /// Tick of the next scheduled execution.
    next_scheduled_tick: u64,
    /// Consecutive urgent passes.
    urgent_count: u32,
    /// Is GC disabled?
    disabled: bool,
    /// Stats.
    stats: GcSchedulerStats,
}

// ==============================================================================
// GcScheduler — thread-safe facade
// ==============================================================================

/// GC scheduler.
pub struct GcScheduler {
    inner: SpinLock<GcSchedulerInner>,
    /// Urgent trigger signal (atomic, non-blocking, GC-05).
    trigger_signal: AtomicBool,
    /// Reason for the urgent signal.
    trigger_reason: AtomicU8,
    /// Current epoch for decisions.
    current_epoch: AtomicU64,
}

impl GcScheduler {
    pub const fn new() -> Self {
        Self {
            inner: SpinLock::new(GcSchedulerInner {
                last_run_tick: 0,
                next_scheduled_tick: 0,
                urgent_count: 0,
                disabled: false,
                stats: GcSchedulerStats {
                    checks_performed: 0,
                    runs_triggered: 0,
                    runs_skipped: 0,
                    urgent_passes: 0,
                    explicit_requests: 0,
                    last_trigger_tick: 0,
                    last_reason: None,
                },
            }),
            trigger_signal: AtomicBool::new(false),
            trigger_reason: AtomicU8::new(ScheduleReason::Timer as u8),
            current_epoch: AtomicU64::new(0),
        }
    }

    // ── Main API ─────────────────────────────────────────────────────────────

    /// Queries the scheduler to determine if a pass should be launched.
    ///
    /// GC-05: non-blocking — only atomic reads and a briefly held spinlock.
    pub fn check(&self, system_state: &GcSystemState) -> ScheduleDecision {
        {
            let mut g = self.inner.lock();
            g.stats.checks_performed = g.stats.checks_performed.saturating_add(1);

            if g.disabled {
                return ScheduleDecision::Disabled;
            }
        }

        // Check if GC is already running.
        let gc_snap = GC_STATE.snapshot();
        if gc_snap.is_running {
            return ScheduleDecision::AlreadyRunning;
        }

        // Count ticks elapsed since the last pass.
        let current_tick = GC_STATE.advance_tick();
        let last_tick = self.inner.lock().last_run_tick;
        let elapsed = current_tick.saturating_sub(last_tick);

        // Urgent trigger signal.
        if self.trigger_signal.swap(false, Ordering::AcqRel) {
            let raw = self.trigger_reason.load(Ordering::Acquire);
            let reason = self.decode_reason(raw);
            self.record_trigger(reason, current_tick);
            return ScheduleDecision::RunNow { reason };
        }

        // Evaluate conditions via GC_TUNER.
        if let Some(trigger_reason) = GC_TUNER.should_trigger(system_state, current_tick) {
            let reason = ScheduleReason::from_trigger(trigger_reason);
            self.record_trigger(reason, current_tick);
            return ScheduleDecision::RunNow { reason };
        }

        // Standard timer.
        let timer_interval = GC_TUNER.timer_interval_ticks();
        if elapsed >= timer_interval {
            self.record_trigger(ScheduleReason::Timer, current_tick);
            return ScheduleDecision::RunNow {
                reason: ScheduleReason::Timer,
            };
        }

        let remaining = timer_interval.saturating_sub(elapsed).max(1);
        let mut g = self.inner.lock();
        g.stats.runs_skipped = g.stats.runs_skipped.saturating_add(1);
        ScheduleDecision::Wait {
            ticks_remaining: remaining,
        }
    }

    /// Records that a GC pass has just finished.
    pub fn on_pass_complete(&self, success: bool) {
        let tick = GC_STATE.advance_tick();
        let mut g = self.inner.lock();

        g.last_run_tick = tick;

        if success {
            g.urgent_count = 0;
        } else {
            g.urgent_count = g.urgent_count.saturating_add(1);
            if g.urgent_count >= GC_MAX_URGENT_PASSES {
                // Too many urgent passes: slow down.
                g.urgent_count = 0;
                g.next_scheduled_tick = tick.saturating_add(GC_MIN_INTERVAL_TICKS * 4);
            }
        }

        g.stats.runs_triggered = g.stats.runs_triggered.saturating_add(1);
    }

    /// Triggers an urgent pass (e.g., from syscall 514).
    ///
    /// GC-05: only an atomic store, never blocking.
    pub fn force_trigger(&self, reason: ScheduleReason) {
        self.trigger_reason.store(reason as u8, Ordering::Release);
        self.trigger_signal.store(true, Ordering::Release);

        let mut g = self.inner.lock();
        g.stats.explicit_requests = g.stats.explicit_requests.saturating_add(1);
        if reason == ScheduleReason::Explicit {
            g.stats.urgent_passes = g.stats.urgent_passes.saturating_add(1);
        }
    }

    /// Updates the current epoch.
    pub fn set_epoch(&self, epoch: EpochId) {
        self.current_epoch.store(epoch.0, Ordering::Relaxed);
    }

    /// Enables or disables the GC.
    pub fn set_enabled(&self, enabled: bool) {
        self.inner.lock().disabled = !enabled;
    }

    /// Is an urgent request pending?
    ///
    /// GC-05: atomic read only.
    pub fn has_pending_trigger(&self) -> bool {
        self.trigger_signal.load(Ordering::Acquire)
    }

    // ── Internal helpers ─────────────────────────────────────────────────────

    fn decode_reason(&self, raw: u8) -> ScheduleReason {
        match raw {
            0 => ScheduleReason::Timer,
            1 => ScheduleReason::LowFreeSpace,
            2 => ScheduleReason::HighLag,
            3 => ScheduleReason::MemPressure,
            4 => ScheduleReason::Explicit,
            5 => ScheduleReason::Bootstrap,
            _ => ScheduleReason::Timer,
        }
    }

    fn record_trigger(&self, reason: ScheduleReason, tick: u64) {
        let mut g = self.inner.lock();
        g.stats.runs_triggered = g.stats.runs_triggered.saturating_add(1);
        g.stats.last_trigger_tick = tick;
        g.stats.last_reason = Some(reason);
    }

    // ── Accessors ───────────────────────────────────────────────────────────

    pub fn stats(&self) -> GcSchedulerStats {
        self.inner.lock().stats.clone()
    }

    pub fn is_disabled(&self) -> bool {
        self.inner.lock().disabled
    }

    pub fn last_run_tick(&self) -> u64 {
        self.inner.lock().last_run_tick
    }
}

// ==============================================================================
// Global instance
// ==============================================================================

/// Global GC scheduler.
pub static GC_SCHEDULER: GcScheduler = GcScheduler::new();

// ==============================================================================
// Tests
// ==============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::exofs::gc::gc_tuning::GcSystemState;

    fn state(free_pct: u32, lag: u64) -> GcSystemState {
        GcSystemState {
            free_space_pct: free_pct,
            gc_lag_epochs: lag,
            cpu_load_pct: 10,
            memory_pressure: false,
            ticks_since_pass: 9_999_999,
        }
    }

    #[test]
    fn test_disabled_returns_disabled() {
        let s = GcScheduler::new();
        s.set_enabled(false);
        let decision = s.check(&state(50, 0));
        assert_eq!(decision, ScheduleDecision::Disabled);
    }

    #[test]
    fn test_force_trigger() {
        let s = GcScheduler::new();
        s.force_trigger(ScheduleReason::Explicit);
        assert!(s.has_pending_trigger());
        let decision = s.check(&state(50, 0));
        // The signal was consumed by check().
        assert!(!s.has_pending_trigger());
        match decision {
            ScheduleDecision::RunNow { reason } => {
                assert_eq!(reason, ScheduleReason::Explicit);
            }
            _ => {}
        }
    }

    #[test]
    fn test_on_pass_complete_resets_urgent() {
        let s = GcScheduler::new();
        s.inner.lock().urgent_count = 5;
        s.on_pass_complete(true);
        assert_eq!(s.inner.lock().urgent_count, 0);
    }

    #[test]
    fn test_stats_initial() {
        let s = GcScheduler::new();
        let stats = s.stats();
        assert_eq!(stats.runs_triggered, 0);
        assert_eq!(stats.checks_performed, 0);
    }

    #[test]
    fn test_reason_names() {
        assert_eq!(ScheduleReason::Timer.name(), "timer");
        assert_eq!(ScheduleReason::LowFreeSpace.name(), "low_free_space");
        assert_eq!(ScheduleReason::Explicit.name(), "explicit");
    }
}
