// kernel/src/fs/exofs/core/epoch_id.rs
//
// ═══════════════════════════════════════════════════════════════════════════════
// EpochId — monotonic counter, state machine, epoch arithmetic
// Ring 0 · no_std · Exo-OS
// ═══════════════════════════════════════════════════════════════════════════════
//
// RULES:
//   EPOCH-01: Monotonically increasing EpochId, never decreasing.
//   EPOCH-02: Value 0 = invalid. First valid epoch = 1.
//   EPOCH-03: u64 overflow -> explicit error (never silent, wrapping forbidden).
//   EPOCH-04: Strictly sequential state transitions.
//   EPOCH-05: GC can only collect an epoch in GcEligible state.

use crate::fs::exofs::core::error::{ExofsError, ExofsResult};
use crate::fs::exofs::core::types::EpochId;
use core::sync::atomic::{AtomicU64, Ordering};

// ─────────────────────────────────────────────────────────────────────────────
// Global monotonic epoch counter
// ─────────────────────────────────────────────────────────────────────────────

/// Global counter for the next EpochId to allocate.
/// Initialized to 1 (0 = invalid, rule EPOCH-02).
static EPOCH_COUNTER: AtomicU64 = AtomicU64::new(1);

/// Attempts to allocate the next valid EpochId (atomically increments).
#[inline]
pub fn try_next_epoch_id() -> ExofsResult<EpochId> {
    let prev = EPOCH_COUNTER.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |cur| {
        cur.checked_add(1).filter(|_| cur != u64::MAX)
    });
    let prev = prev.map_err(|_| ExofsError::EpochOverflow)?;
    if prev == u64::MAX {
        return Err(ExofsError::EpochOverflow);
    }
    Ok(EpochId(prev))
}

/// Allocates and returns the next valid EpochId.
///
/// Compatibility with legacy callers: on overflow, returns the
/// sentinel `EpochId(u64::MAX)` without advancing the counter.
#[inline]
pub fn next_epoch_id() -> EpochId {
    try_next_epoch_id().unwrap_or(EpochId(u64::MAX))
}

/// Returns the current EpochId without incrementing it.
#[inline]
pub fn current_epoch_id() -> EpochId {
    EpochId(
        EPOCH_COUNTER
            .load(Ordering::Relaxed)
            .saturating_sub(1)
            .max(1),
    )
}

/// Restores the epoch counter at boot from the persisted on-disk value.
///
/// # Safety
/// Must be called ONCE ONLY during mount, before any allocation.
/// No thread may allocate EpochIds concurrently.
pub fn restore_epoch_counter(last_committed: EpochId) {
    let next = last_committed.0.saturating_add(1);
    // Never regress below the current value (safety).
    let cur = EPOCH_COUNTER.load(Ordering::Relaxed);
    if next > cur {
        EPOCH_COUNTER.store(next, Ordering::SeqCst);
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// EpochState — epoch lifecycle state machine
// ─────────────────────────────────────────────────────────────────────────────

/// Lifecycle state of an Epoch.
///
/// Allowed transitions:
///   Open -> Committing -> Committed -> GcEligible -> GcPending -> Collected
///   Open -> Aborted
#[repr(u8)]
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub enum EpochState {
    /// Open epoch: transactions currently accumulating.
    Open = 0,
    /// Commit in progress (3 NVMe barriers in flight) — EPOCH_LOCK write.
    Committing = 1,
    /// Epoch hardened on disk with the 3 NVMe barriers.
    Committed = 2,
    /// GC delay elapsed (>= GC_MIN_EPOCH_DELAY newer epochs exist).
    GcEligible = 3,
    /// GC has marked the epoch for collection — work item queued.
    GcPending = 4,
    /// All P-Blobs in the epoch have been freed.
    Collected = 5,
    /// Commit aborted (panic, power loss during Committing).
    Aborted = 6,
}

impl EpochState {
    /// Converts from the on-disk value (u8).
    #[inline]
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::Open),
            1 => Some(Self::Committing),
            2 => Some(Self::Committed),
            3 => Some(Self::GcEligible),
            4 => Some(Self::GcPending),
            5 => Some(Self::Collected),
            6 => Some(Self::Aborted),
            _ => None,
        }
    }

    /// On-disk serialization.
    #[inline]
    pub fn as_u8(self) -> u8 {
        self as u8
    }

    /// Returns true if the epoch is in a terminal state (Collected or Aborted).
    #[inline]
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Collected | Self::Aborted)
    }

    /// Returns true if the epoch is readable (committed or newer).
    #[inline]
    pub fn is_readable(self) -> bool {
        matches!(self, Self::Committed | Self::GcEligible | Self::GcPending)
    }

    /// Returns true if the epoch can be committed.
    #[inline]
    pub fn can_commit(self) -> bool {
        matches!(self, Self::Open)
    }

    /// Returns true if GC can collect this epoch.
    #[inline]
    pub fn is_gc_eligible(self) -> bool {
        matches!(self, Self::GcEligible | Self::GcPending)
    }

    /// Applies the requested transition. Returns Err if illegal.
    pub fn transition(self, to: Self) -> Result<Self, &'static str> {
        let ok = match (self, to) {
            (Self::Open, Self::Committing) => true,
            (Self::Open, Self::Aborted) => true,
            (Self::Committing, Self::Committed) => true,
            (Self::Committing, Self::Aborted) => true,
            (Self::Committed, Self::GcEligible) => true,
            (Self::GcEligible, Self::GcPending) => true,
            (Self::GcPending, Self::Collected) => true,
            _ => false,
        };
        if ok {
            Ok(to)
        } else {
            Err("illegal epoch state transition")
        }
    }
}

impl core::fmt::Display for EpochState {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Open => write!(f, "Open"),
            Self::Committing => write!(f, "Committing"),
            Self::Committed => write!(f, "Committed"),
            Self::GcEligible => write!(f, "GcEligible"),
            Self::GcPending => write!(f, "GcPending"),
            Self::Collected => write!(f, "Collected"),
            Self::Aborted => write!(f, "Aborted"),
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// EpochStats — statistics for an individual epoch
// ─────────────────────────────────────────────────────────────────────────────

/// Statistics collected during an epoch's lifetime.
///
/// Stored in RAM only — never persisted directly on-disk.
/// The summary is included in the EpochRecord on commit.
#[derive(Copy, Clone, Debug, Default)]
pub struct EpochStats {
    /// Number of objects created in this epoch.
    pub objects_created: u32,
    /// Number of objects deleted (soft-delete) in this epoch.
    pub objects_deleted: u32,
    /// Number of blobs allocated in this epoch.
    pub blobs_allocated: u32,
    /// Number of blobs freed (ref decrements -> 0) in this epoch.
    pub blobs_freed: u32,
    /// Bytes written in this epoch (raw data).
    pub bytes_written: u64,
    /// Number of relations created in this epoch.
    pub relations_created: u32,
    /// Number of snapshots created in this epoch.
    pub snapshots_created: u16,
    /// Number of paths modified in this epoch.
    pub paths_modified: u32,
    /// Kernel tick at epoch start (for commit duration).
    pub open_tick: u64,
    /// Kernel tick at commit end.
    pub commit_tick: u64,
}

impl EpochStats {
    pub const fn new(open_tick: u64) -> Self {
        let mut s = Self {
            open_tick,
            ..EpochStats {
                objects_created: 0,
                objects_deleted: 0,
                blobs_allocated: 0,
                blobs_freed: 0,
                bytes_written: 0,
                relations_created: 0,
                snapshots_created: 0,
                paths_modified: 0,
                open_tick: 0,
                commit_tick: 0,
            }
        };
        s.open_tick = open_tick;
        s
    }

    /// Commit duration in ticks.
    #[inline]
    pub fn commit_duration_ticks(&self) -> u64 {
        self.commit_tick.saturating_sub(self.open_tick)
    }

    /// True if no modifications occurred (empty epoch).
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.objects_created == 0
            && self.objects_deleted == 0
            && self.blobs_allocated == 0
            && self.bytes_written == 0
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// EpochRange — epoch interval iterator
// ─────────────────────────────────────────────────────────────────────────────

/// Inclusive interval of EpochIds [start, end].
///
/// Used by GC, recovery, and snapshots to iterate
/// over epoch ranges without allocation.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct EpochRange {
    pub start: EpochId,
    pub end: EpochId,
}

impl EpochRange {
    /// Creates an EpochRange [start, end] (inclusive of both bounds).
    ///
    /// # Panics
    /// Panics if start > end (inverted interval = bug).
    #[inline]
    pub fn new(start: EpochId, end: EpochId) -> Self {
        assert!(start.0 <= end.0, "EpochRange: start > end");
        Self { start, end }
    }

    /// Creates a range of a single epoch.
    #[inline]
    pub fn single(id: EpochId) -> Self {
        Self { start: id, end: id }
    }

    /// Number of epochs in the range (may exceed usize on 32-bit archs).
    #[inline]
    pub fn count(&self) -> u64 {
        self.end.0.saturating_sub(self.start.0).saturating_add(1)
    }

    /// True if the epoch is in the range.
    #[inline]
    pub fn contains(&self, id: EpochId) -> bool {
        id.0 >= self.start.0 && id.0 <= self.end.0
    }

    /// True if the two ranges overlap.
    #[inline]
    pub fn overlaps(&self, other: &Self) -> bool {
        self.start.0 <= other.end.0 && other.start.0 <= self.end.0
    }

    /// Intersection of two ranges. None if disjoint.
    #[inline]
    pub fn intersection(&self, other: &Self) -> Option<Self> {
        let s = self.start.0.max(other.start.0);
        let e = self.end.0.min(other.end.0);
        if s > e {
            None
        } else {
            Some(Self {
                start: EpochId(s),
                end: EpochId(e),
            })
        }
    }

    /// Extends the range to include `id`.
    #[inline]
    pub fn extend_to(&mut self, id: EpochId) {
        if id.0 < self.start.0 {
            self.start = id;
        }
        if id.0 > self.end.0 {
            self.end = id;
        }
    }

    /// Simple iterator (returns all EpochIds as u64).
    pub fn iter_u64(&self) -> impl Iterator<Item = u64> {
        self.start.0..=self.end.0
    }
}

impl core::fmt::Display for EpochRange {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "[{}..={}]", self.start.0, self.end.0)
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// EpochId utility functions
// ─────────────────────────────────────────────────────────────────────────────

/// Epoch comparator: returns the newer epoch.
#[inline]
pub fn max_epoch(a: EpochId, b: EpochId) -> EpochId {
    if a.0 >= b.0 {
        a
    } else {
        b
    }
}

/// Epoch comparator: returns the older epoch.
#[inline]
pub fn min_epoch(a: EpochId, b: EpochId) -> EpochId {
    if a.0 <= b.0 {
        a
    } else {
        b
    }
}

/// Checks whether two epochs can coexist without u64 wrap risk.
///
/// Distance > u64::MAX/2 -> likely wrap or corrupted data (rule EPOCH-03).
#[inline]
pub fn epoch_distance_sane(old: EpochId, new: EpochId) -> bool {
    if new.0 < old.0 {
        return false;
    }
    new.0 - old.0 < (u64::MAX / 2)
}

/// Returns true if epoch `query` is within the window [base, base+window).
#[inline]
pub fn epoch_in_window(base: EpochId, window: u64, query: EpochId) -> bool {
    query.0 >= base.0 && query.0 < base.0.saturating_add(window)
}

/// Returns the number of epochs between `old` and `new` (positive sign = forward).
///
/// Returns None if the distance exceeds u64::MAX/2 (likely corruption).
#[inline]
pub fn epoch_distance(old: EpochId, new: EpochId) -> Option<u64> {
    if new.0 < old.0 {
        return None;
    }
    let d = new.0 - old.0;
    if d >= u64::MAX / 2 {
        None
    } else {
        Some(d)
    }
}

/// True if `candidate` is at least `min_delay` epochs after `reference`.
///
/// Used by GC to verify the GC_MIN_EPOCH_DELAY rule (RULE GC-02).
#[inline]
pub fn epoch_gc_eligible(reference: EpochId, candidate: EpochId, min_delay: u64) -> bool {
    candidate.0 >= reference.0.saturating_add(min_delay)
}

/// Returns the previous EpochId, or INVALID if already at 1.
#[inline]
pub fn epoch_prev(id: EpochId) -> EpochId {
    if id.0 <= 1 {
        EpochId::INVALID
    } else {
        EpochId(id.0 - 1)
    }
}

/// Clamps an EpochId between two bounds (useful for journal traversal).
#[inline]
pub fn epoch_clamp(id: EpochId, lo: EpochId, hi: EpochId) -> EpochId {
    if id.0 < lo.0 {
        lo
    } else if id.0 > hi.0 {
        hi
    } else {
        id
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// EpochCommitSummary — compact summary for persistence
// ─────────────────────────────────────────────────────────────────────────────

/// Compact summary of a committed epoch — included in the on-disk EpochRecord.
#[repr(C)]
#[derive(Copy, Clone, Debug, Default)]
pub struct EpochCommitSummary {
    pub epoch_id: u64,
    pub bytes_written: u64,
    pub objects_delta: i32, // = created - deleted (may be negative)
    pub blobs_freed: u32,
    pub commit_duration: u32, // ticks (saturated at u32::MAX)
    pub state: u8,            // EpochState as u8
    pub flags: u8,            // EpochFlags
    pub _pad: [u8; 2],
}

const _: () = assert!(
    core::mem::size_of::<EpochCommitSummary>() == 32,
    "EpochCommitSummary ABI size changed — verifier resume/commit epoch"
);

impl EpochCommitSummary {
    pub fn from_stats(epoch_id: EpochId, stats: &EpochStats, state: EpochState, flags: u8) -> Self {
        let objects_delta = (stats.objects_created as i64 - stats.objects_deleted as i64)
            .clamp(i32::MIN as i64, i32::MAX as i64) as i32;
        let commit_duration = stats.commit_duration_ticks().min(u32::MAX as u64) as u32;
        Self {
            epoch_id: epoch_id.0,
            bytes_written: stats.bytes_written,
            objects_delta,
            blobs_freed: stats.blobs_freed,
            commit_duration,
            state: state as u8,
            flags,
            _pad: [0; 2],
        }
    }

    /// Returns the encapsulated EpochId.
    #[inline]
    pub fn epoch_id(&self) -> EpochId {
        EpochId(self.epoch_id)
    }

    /// Returns the epoch state from the summary.
    #[inline]
    pub fn state(&self) -> Option<EpochState> {
        EpochState::from_u8(self.state)
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// EpochWindow — sliding window over active epochs
// ─────────────────────────────────────────────────────────────────────────────

/// Sliding window over the last N epochs (for GC and retention).
///
/// Maintains [oldest_pinned .. current] as the active epoch window.
/// Any epoch outside this window is a GC candidate.
#[derive(Copy, Clone, Debug)]
pub struct EpochWindow {
    /// First epoch still referenced (pinned by a snapshot or an active reader).
    pub oldest_pinned: u64,
    /// Current epoch (epoch currently under construction).
    pub current: u64,
    /// Maximum allowed window size (configuration).
    pub max_window: u32,
}

impl EpochWindow {
    /// Creates an initial window with a single epoch (boot).
    pub fn new(initial_epoch: u64, max_window: u32) -> Self {
        Self {
            oldest_pinned: initial_epoch,
            current: initial_epoch,
            max_window,
        }
    }

    /// Advances the window to a new current epoch.
    pub fn advance(&mut self, new_current: u64) {
        if new_current > self.current {
            self.current = new_current;
        }
        // Trim oldest_pinned if the window grows too large.
        let window_size = self.current.saturating_sub(self.oldest_pinned);
        if window_size > self.max_window as u64 {
            self.oldest_pinned = self.current.saturating_sub(self.max_window as u64);
        }
    }

    /// Pins an epoch (prevents it from being collected).
    ///
    /// If `epoch` is older than oldest_pinned, updates oldest_pinned.
    pub fn pin(&mut self, epoch: u64) {
        if epoch < self.oldest_pinned {
            self.oldest_pinned = epoch;
        }
    }

    /// Returns the current window size in epochs.
    pub fn size(&self) -> u64 {
        self.current.saturating_sub(self.oldest_pinned)
    }

    /// True if an epoch is inside the active window (not a GC candidate).
    pub fn is_active(&self, epoch: u64) -> bool {
        epoch >= self.oldest_pinned && epoch <= self.current
    }

    /// True if an epoch is a GC candidate (outside the window).
    pub fn is_gc_candidate(&self, epoch: u64) -> bool {
        epoch < self.oldest_pinned
    }

    /// True if the window is at maximum capacity.
    pub fn is_full(&self) -> bool {
        self.size() >= self.max_window as u64
    }
}

// ─────────────────────────────────────────────────────────────────────────────
