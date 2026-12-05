// kernel/src/fs/exofs/epoch/epoch_gc.rs
//
// =============================================================================
// GC → Epoch interface: collection window calculation + deferred queue
// Ring 0 · no_std · Exo-OS
// =============================================================================
//
// This module answers the key GC question:
// "Up to which epoch can I safely collect?"
//
// RULE DEAD-01 : This module NEVER acquires EPOCH_COMMIT_LOCK.
//                It only reads atomics and the pin table.
// RULE GC-04   : Never collect an epoch pinned by a snapshot.
// RULE ARITH-02: checked_add/saturating_sub for all arithmetic.
// RULE OOM-02  : try_reserve(1)? before push().

use core::fmt;
use core::sync::atomic::{AtomicU64, Ordering};

use alloc::vec::Vec;

use crate::fs::exofs::core::{DiskOffset, EpochId, ExofsError, ExofsResult, ObjectId};
use crate::fs::exofs::epoch::epoch_stats::EPOCH_STATS;

// =============================================================================
// Constants
// =============================================================================

/// Maximum number of entries in DeferredDeleteQueue.
pub const GC_DEFERRED_QUEUE_MAX: usize = 4096;

/// Default grace period (epochs to keep before collection).
pub const GC_DEFAULT_GRACE_EPOCHS: u64 = 4;

// =============================================================================
// GcEpochWindow — safe collection window
// =============================================================================

/// Window of collectable epochs computed by the GC scheduler.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct GcEpochWindow {
    /// First collectable epoch (inclusive).
    pub from_epoch: EpochId,
    /// Last collectable epoch (exclusive).
    pub until_epoch: EpochId,
    /// Number of epochs in the window.
    pub count: u64,
}

impl GcEpochWindow {
    /// Empty window (nothing to collect).
    pub const fn empty() -> Self {
        Self {
            from_epoch: EpochId(0),
            until_epoch: EpochId(0),
            count: 0,
        }
    }

    /// True if the window is empty (count == 0).
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    /// True if the given epoch is inside the collection window.
    #[inline]
    pub fn contains(&self, epoch: EpochId) -> bool {
        !self.is_empty() && epoch.0 >= self.from_epoch.0 && epoch.0 < self.until_epoch.0
    }
}

impl fmt::Display for GcEpochWindow {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "GcWindow[{}..{}) count={}",
            self.from_epoch.0, self.until_epoch.0, self.count
        )
    }
}

// =============================================================================
// compute_gc_window — safe window computation
// =============================================================================

/// Computes the window of epochs safe to collect.
///
/// # Parameters
/// - `current_epoch`   : current epoch (will be EXCLUDED from the window).
/// - `oldest_pinned`   : oldest epoch pinned by a snapshot (if any).
/// - `grace_epochs`    : minimum number of epochs to retain (safety buffer).
///
/// # Algorithm
/// ```text
/// soft_limit = current_epoch - grace_epochs
/// hard_limit = oldest_pinned (if pin active)
/// until_exclusive = min(soft_limit, hard_limit)
/// ```
///
/// RULE DEAD-01 : Never acquire EPOCH_COMMIT_LOCK here.
/// RULE ARITH-02: saturating_sub to avoid underflow.
pub fn compute_gc_window(
    current_epoch: EpochId,
    oldest_pinned: Option<EpochId>,
    grace_epochs: u64,
) -> GcEpochWindow {
    let current_val = current_epoch.0;

    // Lower bound: grace period.
    let soft_limit = current_val.saturating_sub(grace_epochs);

    // Upper bound: pin constraint.
    let upper = match oldest_pinned {
        Some(pinned) if pinned.0 < soft_limit => pinned.0,
        _ => soft_limit,
    };

    if upper == 0 {
        return GcEpochWindow::empty();
    }

    GcEpochWindow {
        from_epoch: EpochId(0),
        until_epoch: EpochId(upper),
        count: upper,
    }
}

/// True if the given epoch is inside the collection window.
#[inline]
pub fn epoch_is_collectable(epoch: EpochId, window: &GcEpochWindow) -> bool {
    window.contains(epoch)
}

/// Computes the lag between the current epoch and the oldest uncollected epoch.
///
/// High lag indicates that GC is falling behind.
#[inline]
pub fn gc_epoch_lag(current_epoch: EpochId, oldest_uncollected: EpochId) -> u64 {
    current_epoch.0.saturating_sub(oldest_uncollected.0)
}

// =============================================================================
// DeferredDeleteEntry — a deferred deletion
// =============================================================================

/// Reason why the deletion was deferred.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum DeferReason {
    /// Epoch still pinned by a snapshot.
    PinnedSnapshot = 0,
    /// Epoch within the grace period.
    GracePeriod = 1,
    /// GC queue full (backpressure).
    QueueFull = 2,
    /// Current epoch (never collectable).
    CurrentEpoch = 3,
}

/// An entry in the deferred deletions queue.
#[derive(Copy, Clone, Debug)]
pub struct DeferredDeleteEntry {
    /// Identifier of the object to delete.
    pub object_id: ObjectId,
    /// Epoch in which the deletion was recorded.
    pub del_epoch: EpochId,
    /// Disk offset of the data block to free.
    pub data_offset: DiskOffset,
    /// Block size in bytes.
    pub size_bytes: u64,
    /// Deferral reason.
    pub reason: DeferReason,
}

impl DeferredDeleteEntry {
    /// Creates a deferred deletion entry.
    pub fn new(
        object_id: ObjectId,
        del_epoch: EpochId,
        data_offset: DiskOffset,
        size_bytes: u64,
        reason: DeferReason,
    ) -> Self {
        Self {
            object_id,
            del_epoch,
            data_offset,
            size_bytes,
            reason,
        }
    }
}

// =============================================================================
// DeferredDeleteQueue — deferred deletions queue
// =============================================================================

/// FIFO queue of deletions deferred by GC.
///
/// RULE DEAD-01 : This structure IS NOT protected by EPOCH_COMMIT_LOCK.
///                It has its own SpinLock (provided by the caller).
pub struct DeferredDeleteQueue {
    entries: Vec<DeferredDeleteEntry>,
    max_size: usize,
    total_pushed: u64,
    total_drained: u64,
}

impl DeferredDeleteQueue {
    /// Creates an empty queue with a maximum size.
    pub fn new(max_size: usize) -> Self {
        Self {
            entries: Vec::new(),
            max_size,
            total_pushed: 0,
            total_drained: 0,
        }
    }

    /// Returns the maximum size of the queue.
    #[inline]
    pub fn max_size(&self) -> usize {
        self.max_size
    }

    /// Returns the current number of entries.
    #[inline]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// True if the queue is empty.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// True if the queue is full.
    #[inline]
    pub fn is_full(&self) -> bool {
        self.entries.len() >= self.max_size
    }

    /// Adds an entry to the queue.
    ///
    /// RULE OOM-02: try_reserve(1)? before push().
    /// Returns Err(NoMemory) if OOM, Err(EpochFull) on backpressure.
    pub fn push(&mut self, entry: DeferredDeleteEntry) -> ExofsResult<()> {
        if self.entries.len() >= self.max_size {
            return Err(ExofsError::EpochFull);
        }
        self.entries
            .try_reserve(1)
            .map_err(|_| ExofsError::NoMemory)?;
        self.entries.push(entry);
        self.total_pushed = self.total_pushed.saturating_add(1);
        Ok(())
    }

    /// Drains all collectable entries according to the window.
    ///
    /// Returns entries whose epoch falls within the window.
    /// Keeps the remaining ones.
    ///
    /// RULE RECUR-01: iterative traversal (no recursion).
    /// RULE OOM-02: try_reserve for the resulting Vec.
    pub fn drain_collectable(
        &mut self,
        window: &GcEpochWindow,
    ) -> ExofsResult<Vec<DeferredDeleteEntry>> {
        if window.is_empty() {
            return Ok(Vec::new());
        }
        let mut collectables: Vec<DeferredDeleteEntry> = Vec::new();
        let mut remaining: Vec<DeferredDeleteEntry> = Vec::new();
        let n = self.entries.len();
        collectables
            .try_reserve(n)
            .map_err(|_| ExofsError::NoMemory)?;
        remaining.try_reserve(n).map_err(|_| ExofsError::NoMemory)?;
        // RULE RECUR-01: iterative loop.
        for entry in self.entries.drain(..) {
            if window.contains(entry.del_epoch) {
                collectables.push(entry);
            } else {
                remaining.push(entry);
            }
        }
        self.total_drained = self.total_drained.saturating_add(collectables.len() as u64);
        self.entries = remaining;
        Ok(collectables)
    }

    /// Snapshot of queue metrics.
    pub fn stats_snapshot(&self) -> DeferredQueueStats {
        DeferredQueueStats {
            current_len: self.entries.len() as u64,
            max_size: self.max_size as u64,
            total_pushed: self.total_pushed,
            total_drained: self.total_drained,
        }
    }
}

/// Deferred queue metrics (atomic snapshot).
#[derive(Copy, Clone, Debug)]
pub struct DeferredQueueStats {
    pub current_len: u64,
    pub max_size: u64,
    pub total_pushed: u64,
    pub total_drained: u64,
}

// =============================================================================
// GcSafetyCheck — validation before collection

/// Safety validation token before triggering a GC cycle.
/// Produced by `gc_safety_check()` — must be passed to `run_gc_cycle()`.
pub struct GcSafetyCheck {
    /// true if GC can proceed without risk of overwriting active data.
    pub safe: bool,
}
// =============================================================================

/// Result of a GC safety check.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum GcCheckResult {
    /// Collection allowed.
    Safe,
    /// Collection blocked (reason provided).
    Blocked(GcBlockReason),
}

/// Reason why GC collection is blocked.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum GcBlockReason {
    /// Commit in progress (inverse RULE DEAD-01 — commit blocks GC).
    CommitInProgress,
    /// Empty window (nothing to collect).
    EmptyWindow,
    /// Epoch within the grace period.
    GracePeriod,
    /// Epoch pinned by a snapshot.
    PinnedBySnapshot,
}

/// Checks whether collection is safe for a given epoch.
///
/// RULE DEAD-01: Do NOT acquire EPOCH_COMMIT_LOCK here.
/// This function is non-blocking.
pub fn gc_safety_check(
    epoch: EpochId,
    window: &GcEpochWindow,
    commit_in_prog: bool,
) -> GcCheckResult {
    if commit_in_prog {
        // A commit is in progress: do not collect to avoid a race.
        return GcCheckResult::Blocked(GcBlockReason::CommitInProgress);
    }
    if window.is_empty() {
        return GcCheckResult::Blocked(GcBlockReason::EmptyWindow);
    }
    if !window.contains(epoch) {
        return GcCheckResult::Blocked(GcBlockReason::GracePeriod);
    }
    GcCheckResult::Safe
}

// =============================================================================
// GcStats — atomic GC counters
// =============================================================================

/// Atomic garbage collector counters.
pub struct GcStats {
    /// Number of triggered GC cycles.
    pub cycles: AtomicU64,
    /// Actually collected epochs.
    pub epochs_freed: AtomicU64,
    /// Actually deleted objects / blocks.
    pub objects_freed: AtomicU64,
    /// Drained deferred entries.
    pub entries_drained: AtomicU64,
    /// Blocked cycles (commit in progress).
    pub cycles_blocked: AtomicU64,
    /// Total freed bytes.
    pub bytes_freed: AtomicU64,
}

impl GcStats {
    pub const fn new() -> Self {
        macro_rules! z {
            () => {
                AtomicU64::new(0)
            };
        }
        GcStats {
            cycles: z!(),
            epochs_freed: z!(),
            objects_freed: z!(),
            entries_drained: z!(),
            cycles_blocked: z!(),
            bytes_freed: z!(),
        }
    }

    #[inline]
    pub fn inc_cycles(&self) {
        self.cycles.fetch_add(1, Ordering::Relaxed);
    }
    #[inline]
    pub fn add_epochs_freed(&self, n: u64) {
        self.epochs_freed.fetch_add(n, Ordering::Relaxed);
    }
    #[inline]
    pub fn add_objects_freed(&self, n: u64) {
        self.objects_freed.fetch_add(n, Ordering::Relaxed);
    }
    #[inline]
    pub fn add_entries_drained(&self, n: u64) {
        self.entries_drained.fetch_add(n, Ordering::Relaxed);
    }
    #[inline]
    pub fn inc_cycles_blocked(&self) {
        self.cycles_blocked.fetch_add(1, Ordering::Relaxed);
    }
    #[inline]
    pub fn add_bytes_freed(&self, n: u64) {
        self.bytes_freed.fetch_add(n, Ordering::Relaxed);
    }

    pub fn snapshot(&self) -> GcStatsSnapshot {
        GcStatsSnapshot {
            cycles: self.cycles.load(Ordering::Relaxed),
            epochs_freed: self.epochs_freed.load(Ordering::Relaxed),
            objects_freed: self.objects_freed.load(Ordering::Relaxed),
            entries_drained: self.entries_drained.load(Ordering::Relaxed),
            cycles_blocked: self.cycles_blocked.load(Ordering::Relaxed),
            bytes_freed: self.bytes_freed.load(Ordering::Relaxed),
        }
    }
}

/// Non-atomic snapshot of GC counters.
#[derive(Copy, Clone, Debug)]
pub struct GcStatsSnapshot {
    pub cycles: u64,
    pub epochs_freed: u64,
    pub objects_freed: u64,
    pub entries_drained: u64,
    pub cycles_blocked: u64,
    pub bytes_freed: u64,
}

impl fmt::Display for GcStatsSnapshot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "GcStats{{ cycles={} freed=[epochs={} objs={} bytes={}] blocked={} }}",
            self.cycles,
            self.epochs_freed,
            self.objects_freed,
            self.bytes_freed,
            self.cycles_blocked,
        )
    }
}

/// Global GC statistics singleton.
pub static GC_STATS: GcStats = GcStats::new();

// =============================================================================
// GcCollectionResult — result of a collection cycle
// =============================================================================

/// Result of a GC cycle.
#[derive(Debug)]
pub struct GcCollectionResult {
    /// Number of processed entries.
    pub processed: u64,
    /// Number of actually freed entries.
    pub freed: u64,
    /// Number of freed bytes.
    pub bytes_freed: u64,
    /// Window used.
    pub window_used: GcEpochWindow,
}

/// Executes a GC cycle on the deferred queue.
///
/// # Parameters
/// - `queue`          : deferred deletions queue.
/// - `window`         : collection window computed by `compute_gc_window`.
/// - `commit_in_prog` : true if a commit is in progress.
/// - `free_fn`        : physical block freeing function.
///
/// RULE DEAD-01 : This function NEVER holds EPOCH_COMMIT_LOCK.
/// RULE RECUR-01: strictly iterative loop.
pub fn run_gc_cycle(
    queue: &mut DeferredDeleteQueue,
    window: &GcEpochWindow,
    commit_in_prog: bool,
    free_fn: &dyn Fn(DiskOffset, u64) -> ExofsResult<()>,
) -> ExofsResult<GcCollectionResult> {
    GC_STATS.inc_cycles();
    EPOCH_STATS.inc_gc_cycles();

    if commit_in_prog {
        GC_STATS.inc_cycles_blocked();
        return Ok(GcCollectionResult {
            processed: 0,
            freed: 0,
            bytes_freed: 0,
            window_used: *window,
        });
    }

    let collectables = queue.drain_collectable(window)?;
    let total = collectables.len() as u64;
    let mut freed = 0u64;
    let mut bytes = 0u64;

    // RULE RECUR-01: iterative loop.
    for entry in &collectables {
        match free_fn(entry.data_offset, entry.size_bytes) {
            Ok(()) => {
                freed = freed.saturating_add(1);
                bytes = bytes.saturating_add(entry.size_bytes);
            }
            Err(_) => {
                // Free failure: non-fatal, continue.
            }
        }
    }

    GC_STATS.add_epochs_freed(freed);
    GC_STATS.add_objects_freed(freed);
    GC_STATS.add_bytes_freed(bytes);
    GC_STATS.add_entries_drained(total);
    EPOCH_STATS.add_gc_objects_freed(freed);

    Ok(GcCollectionResult {
        processed: total,
        freed,
        bytes_freed: bytes,
        window_used: *window,
    })
}
