// kernel/src/fs/exofs/gc/gc_state.rs
//
// ==============================================================================
// ExoFS Garbage Collector State Machine
// Ring 0 . no_std . Exo-OS
//
// Valid states: Idle -> Scanning -> Marking -> Sweeping -> Finalizing -> Idle
//
// Compliance:
//   GC-05  : GC always runs in background, never on the critical path
//   GC-03  : grey_queue bounded to MAX_GC_GREY_QUEUE
//   DEAD-01: never acquire EPOCH_COMMIT_LOCK from the GC
// ==============================================================================

use core::fmt;
use core::sync::atomic::{AtomicU64, AtomicU8, Ordering};

use crate::fs::exofs::core::{EpochId, ExofsError, ExofsResult};
use crate::scheduler::sync::spinlock::SpinLock;

// ==============================================================================
// Constants
// ==============================================================================

/// GC protocol version — increment if the state machine changes.
pub const GC_STATE_VERSION: u32 = 1;

/// Maximum timeout for a GC pass in number of logical "ticks".
/// One tick = one iteration of the GC thread main loop.
pub const GC_MAX_PASS_TICKS: u64 = 10_000_000;

/// Maximum number of consecutive GC passes without returning to Idle.
pub const GC_MAX_CONSECUTIVE_PASSES: u32 = 8;

// ==============================================================================
// GcPhase — current phase of the GC pass
// ==============================================================================

/// Current phase of the GC cycle.
///
/// Valid transitions:
///   Idle -> Scanning -> Marking -> Sweeping -> Finalizing -> Idle
///   any phase -> Aborted (on fatal error)
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum GcPhase {
    /// No active pass.
    Idle = 0,
    /// Scanning EpochRoots to build the initial grey queue.
    Scanning = 1,
    /// Tricolor marking phase (White/Grey/Black).
    Marking = 2,
    /// Sweep phase: collecting white blobs.
    Sweeping = 3,
    /// Final phase: orphans, deferred_delete, metrics update.
    Finalizing = 4,
    /// Aborted pass (error or shutdown).
    Aborted = 5,
}

impl GcPhase {
    /// Converts from u8 (for the atomic value).
    pub fn from_u8(v: u8) -> Self {
        match v {
            0 => GcPhase::Idle,
            1 => GcPhase::Scanning,
            2 => GcPhase::Marking,
            3 => GcPhase::Sweeping,
            4 => GcPhase::Finalizing,
            5 => GcPhase::Aborted,
            _ => GcPhase::Aborted,
        }
    }

    /// Returns true if a pass is active.
    pub fn is_active(self) -> bool {
        !matches!(self, GcPhase::Idle | GcPhase::Aborted)
    }

    /// Returns the human-readable phase name.
    pub fn name(self) -> &'static str {
        match self {
            GcPhase::Idle => "Idle",
            GcPhase::Scanning => "Scanning",
            GcPhase::Marking => "Marking",
            GcPhase::Sweeping => "Sweeping",
            GcPhase::Finalizing => "Finalizing",
            GcPhase::Aborted => "Aborted",
        }
    }

    /// Validates the transition to the next phase.
    pub fn can_transition_to(self, next: GcPhase) -> bool {
        matches!(
            (self, next),
            (GcPhase::Idle, GcPhase::Scanning)
                | (GcPhase::Scanning, GcPhase::Marking)
                | (GcPhase::Marking, GcPhase::Sweeping)
                | (GcPhase::Sweeping, GcPhase::Finalizing)
                | (GcPhase::Finalizing, GcPhase::Idle)
                | (_, GcPhase::Aborted)
        )
    }
}

impl fmt::Display for GcPhase {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

// ==============================================================================
// GcPassStats — statistics for a GC pass
// ==============================================================================

/// Statistics collected during a GC pass.
#[derive(Debug, Default, Clone)]
pub struct GcPassStats {
    /// Analyzed epoch.
    pub epoch: u64,
    /// Blobs scanned during the Scanning phase.
    pub blobs_scanned: u64,
    /// Blobs marked live (black) at the end of marking.
    pub blobs_marked_live: u64,
    /// Blobs collected (white at the end of marking).
    pub blobs_swept: u64,
    /// Bytes freed.
    pub bytes_freed: u64,
    /// Orphans collected.
    pub orphans_collected: u64,
    /// Inline objects GC'd.
    pub inline_gc_count: u64,
    /// Cycles detected by cycle_detector.
    pub cycles_detected: u64,
    /// Start tick (logical, not arch::time).
    pub start_tick: u64,
    /// End tick.
    pub end_tick: u64,
    /// true if the pass completed normally.
    pub completed: bool,
    /// Abort reason code if completed=false.
    pub abort_reason: Option<&'static str>,
}

impl GcPassStats {
    /// Duration in logical ticks.
    pub fn duration_ticks(&self) -> u64 {
        self.end_tick.saturating_sub(self.start_tick)
    }

    /// Collection ratio in percent (blobs_swept / blobs_scanned * 100).
    pub fn collect_ratio_x100(&self) -> u64 {
        if self.blobs_scanned == 0 {
            return 0;
        }
        self.blobs_swept.saturating_mul(100) / self.blobs_scanned
    }
}

impl fmt::Display for GcPassStats {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "GcPassStats[epoch={} scan={} live={} swept={} freed={}B orphans={} \
             cycles={} ticks={} ok={}]",
            self.epoch,
            self.blobs_scanned,
            self.blobs_marked_live,
            self.blobs_swept,
            self.bytes_freed,
            self.orphans_collected,
            self.cycles_detected,
            self.duration_ticks(),
            self.completed,
        )
    }
}

// ==============================================================================
// GcStateInner — SpinLock-protected data
// ==============================================================================

/// Mutable GC state data protected by SpinLock.
struct GcStateInner {
    /// Epoch of the current pass.
    current_epoch: Option<EpochId>,
    /// Start logical tick of the current pass.
    pass_start_tick: u64,
    /// Statistics of the last completed pass.
    last_pass: Option<GcPassStats>,
    /// Stats of the in-progress pass (accumulated incrementally).
    current_pass: GcPassStats,
    /// Counter of consecutive passes.
    consecutive_passes: u32,
    /// Global logical tick (incremented by gc_thread on each iteration).
    #[allow(dead_code)]
    logical_tick: u64,
    /// Total number of passes performed since boot.
    total_passes: u64,
    /// Total number of aborted passes.
    total_aborts: u64,
    /// Cumulative bytes freed.
    total_bytes_freed: u64,
}

impl GcStateInner {
    const fn new() -> Self {
        Self {
            current_epoch: None,
            pass_start_tick: 0,
            last_pass: None,
            current_pass: GcPassStats {
                epoch: 0,
                blobs_scanned: 0,
                blobs_marked_live: 0,
                blobs_swept: 0,
                bytes_freed: 0,
                orphans_collected: 0,
                inline_gc_count: 0,
                cycles_detected: 0,
                start_tick: 0,
                end_tick: 0,
                completed: false,
                abort_reason: None,
            },
            consecutive_passes: 0,
            logical_tick: 0,
            total_passes: 0,
            total_aborts: 0,
            total_bytes_freed: 0,
        }
    }
}

// ==============================================================================
// GcState — thread-safe facade
// ==============================================================================

/// Thread-safe GC state machine.
///
/// The phase is stored in an AtomicU8 for lock-free reads.
/// Statistical data is inside a SpinLock<GcStateInner>.
pub struct GcState {
    phase: AtomicU8,
    inner: SpinLock<GcStateInner>,
    /// Independent logical tick counter (incremented by the GC thread).
    tick: AtomicU64,
}

impl GcState {
    pub const fn new() -> Self {
        Self {
            phase: AtomicU8::new(GcPhase::Idle as u8),
            inner: SpinLock::new(GcStateInner::new()),
            tick: AtomicU64::new(0),
        }
    }

    // ── Fast lock-free reads ─────────────────────────────────────────────────

    /// Current phase (atomic read, no lock).
    pub fn phase(&self) -> GcPhase {
        GcPhase::from_u8(self.phase.load(Ordering::Acquire))
    }

    /// Returns true if a pass is active (neither Idle nor Aborted).
    pub fn is_active(&self) -> bool {
        self.phase().is_active()
    }

    /// Returns true if the GC is in the Idle phase.
    pub fn is_idle(&self) -> bool {
        matches!(self.phase(), GcPhase::Idle)
    }

    /// Current logical tick.
    pub fn current_tick(&self) -> u64 {
        self.tick.load(Ordering::Acquire)
    }

    // ── Controlled mutations ─────────────────────────────────────────────────

    /// Increments the logical tick. Called by gc_thread on each iteration.
    pub fn advance_tick(&self) -> u64 {
        self.tick.fetch_add(1, Ordering::AcqRel).saturating_add(1)
    }

    /// Starts a new GC pass on `epoch`.
    ///
    /// Returns `ExofsError::Concurrency` if a pass is already active.
    pub fn begin_pass(&self, epoch: EpochId) -> ExofsResult<()> {
        // Atomic CAS: Idle -> Scanning. Fails if not Idle.
        let idle = GcPhase::Idle as u8;
        let scanning = GcPhase::Scanning as u8;
        self.phase
            .compare_exchange(idle, scanning, Ordering::AcqRel, Ordering::Acquire)
            .map_err(|_| ExofsError::Concurrency)?;

        let tick = self.tick.load(Ordering::Acquire);
        let mut g = self.inner.lock();
        g.current_epoch = Some(epoch);
        g.pass_start_tick = tick;
        g.current_pass = GcPassStats {
            epoch: epoch.0,
            start_tick: tick,
            ..GcPassStats::default()
        };
        g.consecutive_passes = g.consecutive_passes.saturating_add(1);
        Ok(())
    }

    /// Advances the phase (Scanning -> Marking -> Sweeping -> Finalizing).
    ///
    /// Returns `ExofsError::Logic` if the transition is invalid.
    pub fn set_phase(&self, next: GcPhase) -> ExofsResult<()> {
        let current = self.phase();
        if !current.can_transition_to(next) {
            return Err(ExofsError::Logic);
        }
        self.phase.store(next as u8, Ordering::Release);
        Ok(())
    }

    /// Ends the current pass normally. Returns to Idle.
    pub fn end_pass(&self, blobs_swept: u64, bytes_freed: u64) {
        let tick = self.tick.load(Ordering::Acquire);
        {
            let mut g = self.inner.lock();
            g.current_pass.blobs_swept = blobs_swept;
            g.current_pass.bytes_freed = bytes_freed;
            g.current_pass.end_tick = tick;
            g.current_pass.completed = true;
            let stats = g.current_pass.clone();
            g.last_pass = Some(stats);
            g.total_passes = g.total_passes.saturating_add(1);
            g.total_bytes_freed = g.total_bytes_freed.saturating_add(bytes_freed);
            g.current_epoch = None;
        }
        // Return to Idle — always valid from Finalizing or Aborted.
        self.phase.store(GcPhase::Idle as u8, Ordering::Release);
    }

    /// Aborts the current pass with a text reason.
    pub fn abort_pass(&self, reason: &'static str) {
        let tick = self.tick.load(Ordering::Acquire);
        {
            let mut g = self.inner.lock();
            g.current_pass.end_tick = tick;
            g.current_pass.completed = false;
            g.current_pass.abort_reason = Some(reason);
            let stats = g.current_pass.clone();
            g.last_pass = Some(stats);
            g.total_aborts = g.total_aborts.saturating_add(1);
            g.consecutive_passes = 0;
            g.current_epoch = None;
        }
        self.phase.store(GcPhase::Idle as u8, Ordering::Release);
    }

    // ── Incremental stats updates for the current pass ──────────────────────

    /// Records the number of scanned blobs.
    pub fn record_scanned(&self, count: u64) {
        let mut g = self.inner.lock();
        g.current_pass.blobs_scanned = g.current_pass.blobs_scanned.saturating_add(count);
    }

    /// Records blobs marked live.
    pub fn record_marked(&self, count: u64) {
        let mut g = self.inner.lock();
        g.current_pass.blobs_marked_live = g.current_pass.blobs_marked_live.saturating_add(count);
    }

    /// Records collected orphans.
    pub fn record_orphans(&self, count: u64) {
        let mut g = self.inner.lock();
        g.current_pass.orphans_collected = g.current_pass.orphans_collected.saturating_add(count);
    }

    /// Records GC'd inline objects.
    pub fn record_inline_gc(&self, count: u64) {
        let mut g = self.inner.lock();
        g.current_pass.inline_gc_count = g.current_pass.inline_gc_count.saturating_add(count);
    }

    /// Records detected cycles.
    pub fn record_cycles(&self, count: u64) {
        let mut g = self.inner.lock();
        g.current_pass.cycles_detected = g.current_pass.cycles_detected.saturating_add(count);
    }

    // ── Reading statistics ───────────────────────────────────────────────────

    /// Returns the statistics of the last completed pass (copy).
    pub fn last_pass_stats(&self) -> Option<GcPassStats> {
        self.inner.lock().last_pass.clone()
    }

    /// Epoch of the current pass.
    pub fn current_epoch(&self) -> Option<EpochId> {
        self.inner.lock().current_epoch
    }

    /// Total number of passes since boot.
    pub fn total_passes(&self) -> u64 {
        self.inner.lock().total_passes
    }

    /// Total number of aborted passes.
    pub fn total_aborts(&self) -> u64 {
        self.inner.lock().total_aborts
    }

    /// Total bytes freed since boot.
    pub fn total_bytes_freed(&self) -> u64 {
        self.inner.lock().total_bytes_freed
    }

    /// Returns a full snapshot of the current state.
    pub fn snapshot(&self) -> GcStateSnapshot {
        let g = self.inner.lock();
        GcStateSnapshot {
            phase: self.phase(),
            logical_tick: self.tick.load(Ordering::Acquire),
            current_epoch: g.current_epoch,
            total_passes: g.total_passes,
            total_aborts: g.total_aborts,
            total_bytes_freed: g.total_bytes_freed,
            consecutive_passes: g.consecutive_passes,
            is_running: self.phase().is_active(),
        }
    }
}

// ==============================================================================
// GcStateSnapshot — instantaneous view for metrics / debugging
// ==============================================================================

/// Instantaneous view of GC state (lock-free after construction).
#[derive(Debug, Clone)]
pub struct GcStateSnapshot {
    pub phase: GcPhase,
    pub logical_tick: u64,
    pub current_epoch: Option<EpochId>,
    pub total_passes: u64,
    pub total_aborts: u64,
    pub total_bytes_freed: u64,
    pub consecutive_passes: u32,
    /// `true` if the GC is currently running (not Idle, not Aborted).
    pub is_running: bool,
}

impl fmt::Display for GcStateSnapshot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "GC[phase={} tick={} passes={} aborts={} freed={}B]",
            self.phase,
            self.logical_tick,
            self.total_passes,
            self.total_aborts,
            self.total_bytes_freed,
        )
    }
}

// ==============================================================================
// Global instance
// ==============================================================================

/// Global GC state machine instance.
///
/// DEAD-01: no methods here EVER acquire EPOCH_COMMIT_LOCK.
pub static GC_STATE: GcState = GcState::new();

// ==============================================================================
// Tests
// ==============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_phase_transitions_valid() {
        assert!(GcPhase::Idle.can_transition_to(GcPhase::Scanning));
        assert!(GcPhase::Scanning.can_transition_to(GcPhase::Marking));
        assert!(GcPhase::Marking.can_transition_to(GcPhase::Sweeping));
        assert!(GcPhase::Sweeping.can_transition_to(GcPhase::Finalizing));
        assert!(GcPhase::Finalizing.can_transition_to(GcPhase::Idle));
    }

    #[test]
    fn test_phase_transitions_invalid() {
        assert!(!GcPhase::Idle.can_transition_to(GcPhase::Marking));
        assert!(!GcPhase::Marking.can_transition_to(GcPhase::Scanning));
        assert!(!GcPhase::Idle.can_transition_to(GcPhase::Idle));
    }

    #[test]
    fn test_phase_aborted_always_valid() {
        assert!(GcPhase::Idle.can_transition_to(GcPhase::Aborted));
        assert!(GcPhase::Marking.can_transition_to(GcPhase::Aborted));
        assert!(GcPhase::Sweeping.can_transition_to(GcPhase::Aborted));
    }

    #[test]
    fn test_is_active() {
        assert!(!GcPhase::Idle.is_active());
        assert!(!GcPhase::Aborted.is_active());
        assert!(GcPhase::Scanning.is_active());
        assert!(GcPhase::Marking.is_active());
        assert!(GcPhase::Sweeping.is_active());
        assert!(GcPhase::Finalizing.is_active());
    }

    #[test]
    fn test_pass_stats_collect_ratio() {
        let mut s = GcPassStats::default();
        s.blobs_scanned = 1000;
        s.blobs_swept = 250;
        assert_eq!(s.collect_ratio_x100(), 25);
    }

    #[test]
    fn test_pass_stats_zero_scanned() {
        let s = GcPassStats::default();
        assert_eq!(s.collect_ratio_x100(), 0);
    }

    #[test]
    fn test_pass_stats_duration() {
        let mut s = GcPassStats::default();
        s.start_tick = 100;
        s.end_tick = 250;
        assert_eq!(s.duration_ticks(), 150);
    }
}
