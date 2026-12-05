// kernel/src/fs/exofs/epoch/epoch_writeback.rs
//
// ═══════════════════════════════════════════════════════════════════════════════
// Periodic epoch writeback — automatic flush and group commit
// Ring 0 · no_std · Exo-OS
// ═══════════════════════════════════════════════════════════════════════════════
//
// This module manages the automatic commit policy:
//   - Commit if delta > EPOCH_MAX_OBJECTS / 2 (preemptive mode, EPOCH-05).
//   - Periodic commit every N TSC-ticks (configurable).
//   - Forced commit on fsync() from posix_bridge.
//   - Group commit: coalescing nearby commits within a window.
//   - Backpressure: throttling writers when the delta is saturated.
//
// RULE EPOCH-05 : early commit if EpochRoot > 500 objects.
// RULE EPOCH-03 : acquire EPOCH_COMMIT_LOCK before each commit.
// RULE DAG-01   : no storage/ or core/config/ import.
// RULE ARITH-02 : checked_add / saturating_* for all arithmetic.
// RULE OOM-02   : try_reserve before push.

use core::fmt;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

use crate::fs::exofs::core::{EpochId, ExofsResult, EPOCH_MAX_OBJECTS};
use crate::fs::exofs::epoch::epoch_delta::EpochDelta;
use crate::fs::exofs::epoch::epoch_stats::EPOCH_STATS;

// =============================================================================
// Flush reasons
// =============================================================================

/// Reason triggering a flush of the current epoch.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum FlushReason {
    /// Automatic periodic flush (TSC timer elapsed).
    Periodic,
    /// Delta saturated (>= EPOCH_MAX_OBJECTS / 2).
    DeltaFull,
    /// Explicit fsync() from userspace.
    Explicit,
    /// Volume unmount (final flush).
    Umount,
    /// Memory under pressure — preemptive flush.
    MemoryPressure,
    /// External forcing via `force_commit()`.
    Forced,
}

impl fmt::Display for FlushReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FlushReason::Periodic => write!(f, "Periodic"),
            FlushReason::DeltaFull => write!(f, "DeltaFull"),
            FlushReason::Explicit => write!(f, "Explicit"),
            FlushReason::Umount => write!(f, "Umount"),
            FlushReason::MemoryPressure => write!(f, "MemoryPressure"),
            FlushReason::Forced => write!(f, "Forced"),
        }
    }
}

// =============================================================================
// Writeback decision
// =============================================================================

/// Decision returned by the writeback scheduling algorithm.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum WritebackDecision {
    /// No action required — wait for the next tick.
    Hold,
    /// Periodic commit required (timer expired).
    CommitPeriodic,
    /// Immediate commit required (delta saturated).
    CommitImmediate { reason: FlushReason },
    /// Forced commit (fsync, umount, memory pressure).
    CommitForced { reason: FlushReason },
}

impl WritebackDecision {
    /// Returns `true` if the decision implies a commit.
    #[inline]
    pub fn requires_commit(&self) -> bool {
        !matches!(self, WritebackDecision::Hold)
    }

    /// Returns the flush reason if applicable.
    pub fn flush_reason(&self) -> Option<FlushReason> {
        match self {
            WritebackDecision::Hold => None,
            WritebackDecision::CommitPeriodic => Some(FlushReason::Periodic),
            WritebackDecision::CommitImmediate { reason } => Some(*reason),
            WritebackDecision::CommitForced { reason } => Some(*reason),
        }
    }
}

impl fmt::Display for WritebackDecision {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            WritebackDecision::Hold => write!(f, "Hold"),
            WritebackDecision::CommitPeriodic => write!(f, "CommitPeriodic"),
            WritebackDecision::CommitImmediate { reason } => {
                write!(f, "CommitImmediate({})", reason)
            }
            WritebackDecision::CommitForced { reason } => {
                write!(f, "CommitForced({})", reason)
            }
        }
    }
}

// =============================================================================
// Backpressure policy
// =============================================================================

/// Backpressure policy applied to writers.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum BackpressurePolicy {
    /// No restriction — delta < 25% of EPOCH_MAX_OBJECTS.
    None,
    /// Warning — delta >= 25%.
    Warn,
    /// Throttling — delta >= 50%.
    Throttle,
    /// Full blocking — delta >= 90%.
    Block,
}

impl BackpressurePolicy {
    /// Determines the policy from the number of entries in the delta.
    pub fn from_delta_len(len: usize) -> Self {
        let cap = EPOCH_MAX_OBJECTS;
        // Uses integer division to avoid fp arithmetic.
        if len >= cap.saturating_mul(9) / 10 {
            BackpressurePolicy::Block
        } else if len >= cap / 2 {
            BackpressurePolicy::Throttle
        } else if len >= cap / 4 {
            BackpressurePolicy::Warn
        } else {
            BackpressurePolicy::None
        }
    }

    /// Returns `true` if writers must be blocked.
    #[inline]
    pub fn should_block(&self) -> bool {
        matches!(self, BackpressurePolicy::Block)
    }

    /// Returns `true` if writers must be throttled.
    #[inline]
    pub fn should_throttle(&self) -> bool {
        matches!(
            self,
            BackpressurePolicy::Throttle | BackpressurePolicy::Block
        )
    }
}

impl fmt::Display for BackpressurePolicy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            BackpressurePolicy::None => write!(f, "None"),
            BackpressurePolicy::Warn => write!(f, "Warn"),
            BackpressurePolicy::Throttle => write!(f, "Throttle"),
            BackpressurePolicy::Block => write!(f, "Block"),
        }
    }
}

// =============================================================================
// Writeback cycle result
// =============================================================================

/// Result of an executed writeback cycle.
#[derive(Copy, Clone, Debug)]
pub struct WritebackCycleResult {
    /// Committed epoch (None if no commit was performed).
    pub committed_epoch: Option<EpochId>,
    /// Number of committed objects.
    pub object_count: u32,
    /// Cycle duration in TSC cycles.
    pub duration_cycles: u64,
    /// Decision that triggered this cycle.
    pub decision: WritebackDecision,
    /// Backpressure policy at the time of the cycle.
    pub backpressure: BackpressurePolicy,
}

impl WritebackCycleResult {
    /// No-op result (no commit).
    pub const fn noop() -> Self {
        Self {
            committed_epoch: None,
            object_count: 0,
            duration_cycles: 0,
            decision: WritebackDecision::Hold,
            backpressure: BackpressurePolicy::None,
        }
    }
}

// =============================================================================
// Flush scheduler
// =============================================================================

/// Flush scheduler — decides when to trigger a commit.
pub struct FlushSchedule {
    /// Minimum interval between two periodic commits (TSC ticks).
    /// Default: ~10ms at 1 GHz (10,000,000 ticks).
    min_interval_ticks: AtomicU64,
    /// Commit coalescing window (TSC ticks).
    /// During this window, only one commit is triggered.
    coalesce_window_ticks: AtomicU64,
    /// Threshold in % of EPOCH_MAX_OBJECTS triggering an immediate commit.
    /// Stored as numerator for (num / 100) * EPOCH_MAX_OBJECTS.
    preempt_threshold_pct: AtomicU32,
}

impl FlushSchedule {
    /// Creates a scheduler with default values.
    pub const fn new() -> Self {
        Self {
            min_interval_ticks: AtomicU64::new(10_000_000),
            coalesce_window_ticks: AtomicU64::new(1_000_000),
            preempt_threshold_pct: AtomicU32::new(50),
        }
    }

    /// Sets the minimum interval between periodic commits.
    pub fn set_interval(&self, ticks: u64) {
        self.min_interval_ticks
            .store(ticks.max(1), Ordering::Relaxed);
    }

    /// Sets the coalescing window.
    pub fn set_coalesce_window(&self, ticks: u64) {
        self.coalesce_window_ticks.store(ticks, Ordering::Relaxed);
    }

    /// Sets the preemption threshold (0–100%).
    pub fn set_preempt_threshold_pct(&self, pct: u32) {
        let clamped = pct.min(100);
        self.preempt_threshold_pct.store(clamped, Ordering::Relaxed);
    }

    /// Computes the absolute preemption threshold (number of entries).
    pub fn preempt_threshold(&self) -> usize {
        let pct = self.preempt_threshold_pct.load(Ordering::Relaxed) as usize;
        EPOCH_MAX_OBJECTS.saturating_mul(pct) / 100
    }

    /// Returns the minimum interval in TSC ticks.
    pub fn interval_ticks(&self) -> u64 {
        self.min_interval_ticks.load(Ordering::Relaxed)
    }

    /// Returns the coalescing window in TSC ticks.
    pub fn coalesce_window_ticks(&self) -> u64 {
        self.coalesce_window_ticks.load(Ordering::Relaxed)
    }
}

/// Global flush scheduler.
pub static FLUSH_SCHEDULE: FlushSchedule = FlushSchedule::new();

// =============================================================================
// Writeback controller
// =============================================================================

/// Writeback thread controller — shared atomic state.
pub struct WritebackController {
    /// True if the writeback thread is active.
    running: AtomicBool,
    /// TSC of the last completed commit.
    last_commit_tsc: AtomicU64,
    /// Number of periodic commits since startup.
    periodic_commits: AtomicU64,
    /// Number of immediate commits (delta saturated) since startup.
    immediate_commits: AtomicU64,
    /// Number of forced commits (fsync, umount) since startup.
    forced_commits: AtomicU64,
    /// Number of backpressure episodes (throttle or block).
    backpressure_episodes: AtomicU64,
    /// Total number of committed objects.
    total_objects_committed: AtomicU64,
    /// True if a forced commit is pending.
    force_pending: AtomicBool,
    /// Reason for pending forced commit (encoded as u32).
    force_reason_raw: AtomicU32,
}

impl WritebackController {
    /// Creates an initial controller.
    pub const fn new() -> Self {
        Self {
            running: AtomicBool::new(false),
            last_commit_tsc: AtomicU64::new(0),
            periodic_commits: AtomicU64::new(0),
            immediate_commits: AtomicU64::new(0),
            forced_commits: AtomicU64::new(0),
            backpressure_episodes: AtomicU64::new(0),
            total_objects_committed: AtomicU64::new(0),
            force_pending: AtomicBool::new(false),
            force_reason_raw: AtomicU32::new(0),
        }
    }

    /// Starts the writeback thread (single call on mount).
    pub fn start(&self) {
        self.running.store(true, Ordering::SeqCst);
    }

    /// Stops the writeback thread (call on unmount).
    pub fn stop(&self) {
        self.running.store(false, Ordering::SeqCst);
    }

    /// Returns `true` if the thread is active.
    #[inline]
    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::Relaxed)
    }

    /// Records a completed commit (updates counters and TSC).
    pub fn record_commit(&self, reason: FlushReason, tsc_now: u64, object_count: u32) {
        self.last_commit_tsc.store(tsc_now, Ordering::Relaxed);
        self.total_objects_committed
            .fetch_add(object_count as u64, Ordering::Relaxed);

        match reason {
            FlushReason::Periodic => {
                self.periodic_commits.fetch_add(1, Ordering::Relaxed);
            }
            FlushReason::DeltaFull | FlushReason::MemoryPressure => {
                self.immediate_commits.fetch_add(1, Ordering::Relaxed);
                EPOCH_STATS.inc_forced_commits();
            }
            FlushReason::Explicit | FlushReason::Umount | FlushReason::Forced => {
                self.forced_commits.fetch_add(1, Ordering::Relaxed);
            }
        }

        EPOCH_STATS.add_objects_committed(object_count as u64);

        // Clear force_pending if this was a forced commit.
        if matches!(
            reason,
            FlushReason::Forced | FlushReason::Explicit | FlushReason::Umount
        ) {
            self.force_pending.store(false, Ordering::Relaxed);
        }
    }

    /// Returns `true` if a periodic flush is due (TSC elapsed).
    #[inline]
    pub fn needs_periodic_flush(&self, tsc_now: u64) -> bool {
        let last = self.last_commit_tsc.load(Ordering::Relaxed);
        let interval = FLUSH_SCHEDULE.interval_ticks();
        tsc_now.saturating_sub(last) >= interval
    }

    /// Forces a commit on the next writeback tick.
    pub fn request_force_commit(&self, reason: FlushReason) {
        let raw = match reason {
            FlushReason::Explicit => 1u32,
            FlushReason::Umount => 2u32,
            FlushReason::MemoryPressure => 3u32,
            FlushReason::Forced => 4u32,
            _ => 4u32,
        };
        self.force_reason_raw.store(raw, Ordering::Relaxed);
        self.force_pending.store(true, Ordering::Release);
    }

    /// Returns the pending forced commit (if any).
    pub fn take_force_pending(&self) -> Option<FlushReason> {
        if !self.force_pending.load(Ordering::Acquire) {
            return None;
        }
        let raw = self.force_reason_raw.load(Ordering::Relaxed);
        let reason = match raw {
            1 => FlushReason::Explicit,
            2 => FlushReason::Umount,
            3 => FlushReason::MemoryPressure,
            _ => FlushReason::Forced,
        };
        Some(reason)
    }

    /// Records a backpressure episode.
    #[inline]
    pub fn record_backpressure(&self) {
        self.backpressure_episodes.fetch_add(1, Ordering::Relaxed);
    }

    /// Collects a snapshot of controller statistics.
    pub fn stats(&self) -> WritebackStats {
        WritebackStats {
            running: self.running.load(Ordering::Relaxed),
            periodic_commits: self.periodic_commits.load(Ordering::Relaxed),
            immediate_commits: self.immediate_commits.load(Ordering::Relaxed),
            forced_commits: self.forced_commits.load(Ordering::Relaxed),
            backpressure_episodes: self.backpressure_episodes.load(Ordering::Relaxed),
            total_objects_committed: self.total_objects_committed.load(Ordering::Relaxed),
            last_commit_tsc: self.last_commit_tsc.load(Ordering::Relaxed),
        }
    }
}

/// Global writeback controller.
pub static WRITEBACK_CTL: WritebackController = WritebackController::new();

// =============================================================================
// Writeback statistics
// =============================================================================

/// Immutable snapshot of writeback statistics.
#[derive(Debug, Copy, Clone)]
pub struct WritebackStats {
    /// True if the writeback thread is active.
    pub running: bool,
    /// Periodic commits performed.
    pub periodic_commits: u64,
    /// Immediate commits (delta saturated).
    pub immediate_commits: u64,
    /// Forced commits (fsync, umount, etc.).
    pub forced_commits: u64,
    /// Backpressure episodes (throttle + block).
    pub backpressure_episodes: u64,
    /// Total committed objects.
    pub total_objects_committed: u64,
    /// TSC of the last commit.
    pub last_commit_tsc: u64,
}

impl WritebackStats {
    /// Total number of commits (all types combined).
    #[inline]
    pub fn total_commits(&self) -> u64 {
        self.periodic_commits
            .saturating_add(self.immediate_commits)
            .saturating_add(self.forced_commits)
    }
}

impl fmt::Display for WritebackStats {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "WritebackStats {{ running={}, total_commits={}, \
             periodic={}, immediate={}, forced={}, \
             backpressure={}, objects={}, last_tsc={} }}",
            self.running,
            self.total_commits(),
            self.periodic_commits,
            self.immediate_commits,
            self.forced_commits,
            self.backpressure_episodes,
            self.total_objects_committed,
            self.last_commit_tsc,
        )
    }
}

// =============================================================================
// Decision algorithms
// =============================================================================

/// Determines whether a flush should be triggered at `tsc_now`.
///
/// # Priorities (descending order)
/// 1. Pending forced commit (force_pending).
/// 2. Delta >= threshold (immediate commit).
/// 3. Periodic timer expired.
///
/// RULE EPOCH-05: flush if delta.len() >= EPOCH_MAX_OBJECTS / 2.
pub fn should_flush_now(delta: &EpochDelta, tsc_now: u64) -> WritebackDecision {
    // 1. Pending forced commit?
    if let Some(reason) = WRITEBACK_CTL.take_force_pending() {
        return WritebackDecision::CommitForced { reason };
    }

    // 2. Delta saturated?
    let threshold = FLUSH_SCHEDULE.preempt_threshold();
    if delta.len() >= threshold {
        let bp = BackpressurePolicy::from_delta_len(delta.len());
        if bp.should_throttle() {
            WRITEBACK_CTL.record_backpressure();
        }
        return WritebackDecision::CommitImmediate {
            reason: FlushReason::DeltaFull,
        };
    }

    // 3. Periodic timer?
    if WRITEBACK_CTL.needs_periodic_flush(tsc_now) {
        return WritebackDecision::CommitPeriodic;
    }

    WritebackDecision::Hold
}

/// Simplified decision returning `Option<FlushReason>` (legacy compat.).
///
/// Returns `Some(FlushReason)` if a flush is required, `None` otherwise.
#[inline]
pub fn should_flush_now_simple(delta: &EpochDelta, tsc_now: u64) -> Option<FlushReason> {
    should_flush_now(delta, tsc_now).flush_reason()
}

/// Records the result of a flush and updates statistics.
pub fn record_flush(reason: FlushReason, tsc_now: u64, object_count: u32) {
    WRITEBACK_CTL.record_commit(reason, tsc_now, object_count);
}

/// Returns the current backpressure policy for a given delta.
#[inline]
pub fn current_backpressure(delta: &EpochDelta) -> BackpressurePolicy {
    BackpressurePolicy::from_delta_len(delta.len())
}

/// Requests a forced commit on the next writeback tick.
///
/// Thread-safe — can be called from any context.
#[inline]
pub fn request_force_commit(reason: FlushReason) {
    WRITEBACK_CTL.request_force_commit(reason);
}

/// Collects global writeback statistics.
#[inline]
pub fn writeback_stats() -> WritebackStats {
    WRITEBACK_CTL.stats()
}

// =============================================================================
// Group commit buffer
// =============================================================================

/// Entry in the group commit buffer.
#[derive(Copy, Clone, Debug)]
pub struct GroupCommitEntry {
    /// TSC when the write was submitted.
    pub submitted_at: u64,
    /// Number of objects in this write.
    pub object_count: u32,
    /// True if this is an fsync (forced commit).
    pub is_sync: bool,
}

/// Maximum capacity of the group commit buffer.
pub const GROUP_COMMIT_CAPACITY: usize = 32;

/// Group commit buffer — coalesces nearby commits.
///
/// Protected by the external EPOCH_COMMIT_LOCK, so no internal SpinLock.
pub struct GroupCommitBuffer {
    /// Entries pending commit.
    entries: [GroupCommitEntry; GROUP_COMMIT_CAPACITY],
    /// Number of valid entries.
    count: usize,
    /// TSC of the first entry added in the current window.
    window_start_tsc: u64,
    /// Total number of flushes performed.
    total_flushes: u64,
    /// Total number of coalesced entries.
    total_coalesced: u64,
}

impl GroupCommitBuffer {
    /// Creates an empty buffer.
    pub const fn new() -> Self {
        const EMPTY_ENTRY: GroupCommitEntry = GroupCommitEntry {
            submitted_at: 0,
            object_count: 0,
            is_sync: false,
        };
        Self {
            entries: [EMPTY_ENTRY; GROUP_COMMIT_CAPACITY],
            count: 0,
            window_start_tsc: 0,
            total_flushes: 0,
            total_coalesced: 0,
        }
    }

    /// Adds an entry to the buffer.
    ///
    /// Returns `Err(ExofsError::QuotaExceeded)` if the buffer is full.
    pub fn push(&mut self, entry: GroupCommitEntry) -> ExofsResult<()> {
        use crate::fs::exofs::core::ExofsError;
        if self.count >= GROUP_COMMIT_CAPACITY {
            return Err(ExofsError::QuotaExceeded);
        }
        if self.count == 0 {
            self.window_start_tsc = entry.submitted_at;
        }
        self.entries[self.count] = entry;
        self.count = self.count.saturating_add(1);
        Ok(())
    }

    /// Drains the buffer and returns the total object count.
    ///
    /// Called after each successful commit.
    pub fn drain(&mut self) -> GroupCommitSummary {
        let mut total_objects: u32 = 0;
        let mut has_sync = false;
        for i in 0..self.count {
            total_objects = total_objects.saturating_add(self.entries[i].object_count);
            if self.entries[i].is_sync {
                has_sync = true;
            }
        }
        let coalesced = self.count as u64;
        self.total_flushes = self.total_flushes.saturating_add(1);
        self.total_coalesced = self.total_coalesced.saturating_add(coalesced);
        self.count = 0;
        self.window_start_tsc = 0;
        GroupCommitSummary {
            entries_coalesced: coalesced as u32,
            total_objects,
            has_sync,
        }
    }

    /// Returns `true` if the coalescing window has expired.
    pub fn is_window_expired(&self, tsc_now: u64) -> bool {
        if self.count == 0 {
            return false;
        }
        let window = FLUSH_SCHEDULE.coalesce_window_ticks();
        tsc_now.saturating_sub(self.window_start_tsc) >= window
    }

    /// Returns the number of pending entries.
    #[inline]
    pub fn pending_count(&self) -> usize {
        self.count
    }

    /// Returns `true` if the buffer is empty.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    /// Returns `true` if the buffer is full.
    #[inline]
    pub fn is_full(&self) -> bool {
        self.count >= GROUP_COMMIT_CAPACITY
    }

    /// Group commit buffer statistics.
    pub fn stats(&self) -> GroupCommitStats {
        GroupCommitStats {
            pending: self.count as u32,
            total_flushes: self.total_flushes,
            total_coalesced: self.total_coalesced,
        }
    }
}

/// Summary of a drained group commit.
#[derive(Debug, Copy, Clone)]
pub struct GroupCommitSummary {
    /// Number of entries coalesced into this flush.
    pub entries_coalesced: u32,
    /// Total number of objects.
    pub total_objects: u32,
    /// True if at least one fsync was pending.
    pub has_sync: bool,
}

/// Statistics of the GroupCommitBuffer.
#[derive(Debug, Copy, Clone)]
pub struct GroupCommitStats {
    /// Currently pending entries.
    pub pending: u32,
    /// Number of flushes performed.
    pub total_flushes: u64,
    /// Total number of coalesced entries.
    pub total_coalesced: u64,
}

impl fmt::Display for GroupCommitStats {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "GroupCommit {{ pending={}, flushes={}, coalesced={} }}",
            self.pending, self.total_flushes, self.total_coalesced,
        )
    }
}
