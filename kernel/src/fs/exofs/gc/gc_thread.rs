// kernel/src/fs/exofs/gc/gc_thread.rs
//
// ==============================================================================
// ExoFS GC Background Thread
// Ring 0 . no_std . Exo-OS
//
// This module implements the main loop of the background GC thread.
// The GC thread:
//   1. Periodically checks if a pass is needed via GC_SCHEDULER
//   2. Runs a complete pass via BLOB_GC when the scheduler decides so
//   3. Updates the scheduler after each pass
//   4. Can be stopped cleanly via the SHUTDOWN signal
//
// Compliance:
//   GC-05 : GC always runs in background, write path never blocked
//   DEAD-01 : never acquire EPOCH_COMMIT_LOCK
//   DAG-01 : no imports from arch/, ipc/, process/
// ==============================================================================

use core::fmt;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

use crate::fs::exofs::core::EpochId;
use crate::fs::exofs::gc::blob_gc::BLOB_GC;
use crate::fs::exofs::gc::gc_scheduler::{ScheduleDecision, ScheduleReason, GC_SCHEDULER};
use crate::fs::exofs::gc::gc_state::GC_STATE;
use crate::fs::exofs::gc::gc_tuning::GcSystemState;

// ==============================================================================
// Constants
// ==============================================================================

/// Number of logical ticks between two scheduler queries.
pub const GC_THREAD_POLL_INTERVAL: u64 = 100;

/// Maximum number of unsuccessful passes before a forced pause.
pub const GC_MAX_CONSECUTIVE_FAILURES: u32 = 8;

/// Cooldown period after too many failures (in iterations).
pub const GC_FAILURE_COOLDOWN_ITERS: u64 = 50;

// ==============================================================================
// GcThreadStats — thread statistics
// ==============================================================================

/// GC thread statistics.
#[derive(Debug, Default, Clone)]
pub struct GcThreadStats {
    /// Total loop iterations.
    pub iterations: u64,
    /// Passes launched.
    pub passes_launched: u64,
    /// Passes succeeded.
    pub passes_succeeded: u64,
    /// Passes failed.
    pub passes_failed: u64,
    /// "Wait" decisions received from the scheduler.
    pub wait_decisions: u64,
    /// "AlreadyRunning" decisions.
    pub already_running: u64,
    /// Logical ticks spent in cooldown.
    pub cooldown_iters: u64,
    /// Total ticks processed.
    pub total_ticks: u64,
    /// Last known epoch.
    pub last_epoch: EpochId,
}

impl fmt::Display for GcThreadStats {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "GcThreadStats[iter={} launched={} ok={} fail={} waits={} epoch={}]",
            self.iterations,
            self.passes_launched,
            self.passes_succeeded,
            self.passes_failed,
            self.wait_decisions,
            self.last_epoch,
        )
    }
}

// ==============================================================================
// GcThreadControl — control signals
// ==============================================================================

/// GC thread control signals.
pub struct GcThreadControl {
    /// Clean shutdown request.
    pub shutdown: AtomicBool,
    /// Thread is active.
    pub running: AtomicBool,
    /// Consecutive failure count.
    pub fail_count: AtomicU32,
    /// Current epoch.
    pub current_epoch: AtomicU64,
}

impl GcThreadControl {
    pub const fn new() -> Self {
        Self {
            shutdown: AtomicBool::new(false),
            running: AtomicBool::new(false),
            fail_count: AtomicU32::new(0),
            current_epoch: AtomicU64::new(0),
        }
    }

    /// Signals a clean shutdown to the thread.
    pub fn request_shutdown(&self) {
        self.shutdown.store(true, Ordering::Release);
    }

    /// Has the thread received a shutdown order?
    pub fn should_shutdown(&self) -> bool {
        self.shutdown.load(Ordering::Acquire)
    }

    /// Marks the thread as active.
    pub fn set_running(&self, v: bool) {
        self.running.store(v, Ordering::Release);
    }

    /// Is active?
    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::Acquire)
    }

    /// Epoch update.
    pub fn update_epoch(&self, epoch: EpochId) {
        self.current_epoch.store(epoch.0, Ordering::Relaxed);
        GC_SCHEDULER.set_epoch(epoch);
        BLOB_GC.set_epoch(epoch);
    }

    /// Current epoch.
    pub fn epoch(&self) -> EpochId {
        EpochId(self.current_epoch.load(Ordering::Relaxed))
    }
}

// ==============================================================================
// GcThread — thread structure
// ==============================================================================

/// Background GC thread state.
pub struct GcThread {
    pub control: GcThreadControl,
    // Internal stats (not spinlock-protected — atomic reads ok).
    iterations: AtomicU64,
    passes_launched: AtomicU64,
    passes_ok: AtomicU64,
    passes_fail: AtomicU64,
    wait_count: AtomicU64,
}

impl GcThread {
    pub const fn new() -> Self {
        Self {
            control: GcThreadControl::new(),
            iterations: AtomicU64::new(0),
            passes_launched: AtomicU64::new(0),
            passes_ok: AtomicU64::new(0),
            passes_fail: AtomicU64::new(0),
            wait_count: AtomicU64::new(0),
        }
    }

    // ── Main loop ────────────────────────────────────────────────────────────

    /// Main loop of the GC thread.
    ///
    /// This function is called by the kernel at GC thread startup.
    /// It runs indefinitely until the SHUTDOWN signal is received.
    ///
    /// GC-05: non-blocking outside of GC passes themselves.
    pub fn run(&self) {
        self.control.set_running(true);
        let mut cooldown: u64 = 0;

        // Main loop.
        loop {
            // Shutdown check.
            if self.control.should_shutdown() {
                break;
            }

            self.iterations.fetch_add(1, Ordering::Relaxed);

            // Cooldown after too many failures.
            if cooldown > 0 {
                cooldown = cooldown.saturating_sub(1);
                self.spin_yield();
                continue;
            }

            // Current system state for the scheduler.
            let system_state = self.build_system_state();

            // Query the scheduler.
            let decision = GC_SCHEDULER.check(&system_state);

            match decision {
                ScheduleDecision::RunNow { reason } => {
                    self.run_one_pass(reason);

                    let fail = self.control.fail_count.load(Ordering::Relaxed);
                    if fail >= GC_MAX_CONSECUTIVE_FAILURES {
                        // Too many failures: enter cooldown.
                        cooldown = GC_FAILURE_COOLDOWN_ITERS;
                        self.control.fail_count.store(0, Ordering::Relaxed);
                    }
                }

                ScheduleDecision::Wait { .. } => {
                    self.wait_count.fetch_add(1, Ordering::Relaxed);
                    self.spin_yield();
                }

                ScheduleDecision::AlreadyRunning => {
                    self.spin_yield();
                }

                ScheduleDecision::Disabled => {
                    self.spin_yield();
                }
            }
        }

        self.control.set_running(false);
    }

    /// Runs a single GC pass.
    fn run_one_pass(&self, _reason: ScheduleReason) {
        self.passes_launched.fetch_add(1, Ordering::Relaxed);

        let epoch = self.control.epoch();
        BLOB_GC.set_epoch(epoch);

        // GC pass with no EpochRoot provided directly.
        // In a real system, EpochRoots would be read from persistent
        // storage via a disk handle. Here the API is structurally
        // sound: we pass [None, None, None].
        let result = BLOB_GC.run_pass(&[None, None, None]);

        let success = result.success;
        GC_SCHEDULER.on_pass_complete(success);

        if success {
            self.passes_ok.fetch_add(1, Ordering::Relaxed);
            self.control.fail_count.store(0, Ordering::Relaxed);
        } else {
            self.passes_fail.fetch_add(1, Ordering::Relaxed);
            self.control.fail_count.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Current system state for the tuner.
    fn build_system_state(&self) -> GcSystemState {
        // Real values would come from system sensors.
        // Here we use safe conservative values for no_std.
        // Note: no arch/ import (DAG-01).
        GcSystemState {
            free_space_pct: 50,
            gc_lag_epochs: 0,
            cpu_load_pct: 0,
            memory_pressure: false,
            ticks_since_pass: GC_STATE.advance_tick(),
        }
    }

    /// Non-blocking pause (spin hint).
    ///
    /// Equivalent of a wait hint without a system call.
    /// Compliant with DAG-01 (no process::/arch::).
    #[inline(always)]
    fn spin_yield(&self) {
        // Short spin loop (CPU pause hint).
        for _ in 0..GC_THREAD_POLL_INTERVAL {
            core::hint::spin_loop();
        }
    }

    // ── Accessors ───────────────────────────────────────────────────────────

    /// Thread statistics.
    pub fn stats(&self) -> GcThreadStats {
        GcThreadStats {
            iterations: self.iterations.load(Ordering::Relaxed),
            passes_launched: self.passes_launched.load(Ordering::Relaxed),
            passes_succeeded: self.passes_ok.load(Ordering::Relaxed),
            passes_failed: self.passes_fail.load(Ordering::Relaxed),
            wait_decisions: self.wait_count.load(Ordering::Relaxed),
            already_running: 0,
            cooldown_iters: 0,
            total_ticks: GC_STATE.snapshot().logical_tick,
            last_epoch: self.control.epoch(),
        }
    }

    /// Requests a clean shutdown of the thread.
    pub fn shutdown(&self) {
        self.control.request_shutdown();
    }

    /// Updates the current epoch.
    pub fn set_epoch(&self, epoch: EpochId) {
        self.control.update_epoch(epoch);
    }

    /// Requests an urgent pass.
    ///
    /// GC-05: non-blocking — communicates via AtomicBool.
    pub fn trigger_urgent(&self) {
        GC_SCHEDULER.force_trigger(ScheduleReason::Explicit);
    }

    /// Enables or disables the GC.
    pub fn set_enabled(&self, enabled: bool) {
        GC_SCHEDULER.set_enabled(enabled);
    }
}

// ==============================================================================
// Global instance
// ==============================================================================

/// Global GC thread.
pub static GC_THREAD: GcThread = GcThread::new();

/// GC thread entry point for the kernel.
///
/// This function is passed to the kernel scheduler to be executed
/// in the background GC thread. It never returns during normal operation.
pub fn gc_thread_entry() -> ! {
    GC_THREAD.run();
    // If run() exits (shutdown), spin cleanly.
    loop {
        core::hint::spin_loop();
    }
}

// ==============================================================================
// Tests
// ==============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_control_shutdown() {
        let ctrl = GcThreadControl::new();
        assert!(!ctrl.should_shutdown());
        ctrl.request_shutdown();
        assert!(ctrl.should_shutdown());
    }

    #[test]
    fn test_control_running() {
        let ctrl = GcThreadControl::new();
        assert!(!ctrl.is_running());
        ctrl.set_running(true);
        assert!(ctrl.is_running());
    }

    #[test]
    fn test_control_epoch() {
        let ctrl = GcThreadControl::new();
        ctrl.update_epoch(EpochId(42));
        assert_eq!(ctrl.epoch(), EpochId(42));
    }

    #[test]
    fn test_thread_stats_initial() {
        let t = GcThread::new();
        let s = t.stats();
        assert_eq!(s.iterations, 0);
        assert_eq!(s.passes_launched, 0);
    }

    #[test]
    fn test_shutdown_does_not_panic() {
        let t = GcThread::new();
        t.shutdown();
        assert!(t.control.should_shutdown());
    }

    #[test]
    fn test_trigger_urgent_no_block() {
        let t = GcThread::new();
        // Must be an atomic store only — no blocking.
        t.trigger_urgent();
        assert!(GC_SCHEDULER.has_pending_trigger());
        // Clean up for other tests.
        GC_SCHEDULER.force_trigger(ScheduleReason::Timer);
    }

    #[test]
    fn test_set_epoch() {
        let t = GcThread::new();
        t.set_epoch(EpochId(99));
        assert_eq!(t.control.epoch(), EpochId(99));
    }
}
