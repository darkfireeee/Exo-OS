// kernel/src/fs/exofs/epoch/epoch_id.rs
//
// =============================================================================
// EpochId — monotonic counter, full lifecycle, GC windows
// Ring 0 · no_std · Exo-OS
// =============================================================================
//
// EpochId is ExoFS's logical clock. Each commit produces
// exactly one unique, strictly increasing EpochId.
//
// Applied rules:
//   ARITH-02  : checked_add / saturating_* mandatory.
//   LOCK-01   : minimal Ordering suited to the need.
//   RECOV-02  : set_epoch_id_from_recovery() only advances forward.
//   EPOCH-07  : EpochId(0) = invalid (blank or corrupted volume).

use core::cmp::Ordering;
use core::fmt;
use core::sync::atomic::{AtomicU64, Ordering as AOrdering};

use crate::fs::exofs::core::{EpochId, ExofsError, ExofsResult};

// =============================================================================
// Public constants
// =============================================================================

/// Sentinel for "no valid epoch" — blank or structurally invalid volume.
pub const EPOCH_INVALID: EpochId = EpochId(0);

/// First valid epoch — used at volume creation.
pub const EPOCH_FIRST: EpochId = EpochId(1);

/// Imminent wrapping threshold (u64::MAX - 2^32).
/// Practically unreachable, but detected and logged for safety.
const EPOCH_WRAP_SENTINEL: u64 = u64::MAX - (1u64 << 32);

/// Default GC grace window (in number of epochs).
/// A blob with ref_count=0 is only collected if epoch_age >= 2.
pub const DEFAULT_GC_GRACE_WINDOW: u64 = 2;

/// Maximum number of epochs accumulable by writeback before a forced commit.
pub const EPOCH_WRITEBACK_MAX_PENDING: u64 = 8;

/// Minimum epoch age before a blob becomes collectable.
pub const EPOCH_MIN_COLLECT_AGE: u64 = 2;

// =============================================================================
// Global registry of the current EpochId
// =============================================================================

/// Current in-memory epoch (may not be on disk yet).
///
/// Invariant: CURRENT_EPOCH >= 1 after init_epoch_counter().
/// Advances only via allocate_next_epoch_id() or set_epoch_id_from_recovery().
static CURRENT_EPOCH: AtomicU64 = AtomicU64::new(0);

/// Most recent epoch provably persisted (advanced after all 3 NVMe barriers).
static DURABLE_EPOCH: AtomicU64 = AtomicU64::new(0);

/// Global commit sequence number (incremented on each successful commit).
static COMMIT_SEQUENCE: AtomicU64 = AtomicU64::new(0);

// =============================================================================
// Initialization and reset
// =============================================================================

/// Initializes the epoch counter at volume startup.
///
/// Must be called once before any access to the epoch module.
/// If `initial` is EPOCH_INVALID (0), uses EPOCH_FIRST (1).
///
/// # Errors
/// - `ExofsError::AlreadyInitialized` if the counter is already non-zero.
pub fn init_epoch_counter(initial: EpochId) -> ExofsResult<()> {
    let start = if initial.0 == 0 {
        EPOCH_FIRST.0
    } else {
        initial.0
    };
    CURRENT_EPOCH
        .compare_exchange(0, start, AOrdering::AcqRel, AOrdering::Acquire)
        .map_err(|_| ExofsError::AlreadyInitialized)?;
    DURABLE_EPOCH.store(start, AOrdering::Release);
    Ok(())
}

/// Resets the counter (volume remount or test context).
///
/// WARNING: in production, only after a complete unmount.
pub fn reset_epoch_counter() {
    CURRENT_EPOCH.store(0, AOrdering::Release);
    DURABLE_EPOCH.store(0, AOrdering::Release);
    COMMIT_SEQUENCE.store(0, AOrdering::Release);
}

// =============================================================================
// Reading current state
// =============================================================================

/// Current in-memory epoch (not necessarily on disk).
#[inline]
pub fn current_epoch_id() -> EpochId {
    EpochId(CURRENT_EPOCH.load(AOrdering::Acquire))
}

/// Most recent epoch known to be persisted (after NVMe barrier 3).
#[inline]
pub fn durable_epoch_id() -> EpochId {
    EpochId(DURABLE_EPOCH.load(AOrdering::Acquire))
}

/// Sequence number of the last successful commit.
#[inline]
pub fn commit_sequence() -> u64 {
    COMMIT_SEQUENCE.load(AOrdering::Relaxed)
}

/// Number of epochs currently "in flight" (written but not yet durable).
#[inline]
pub fn epochs_in_flight() -> u64 {
    let cur = CURRENT_EPOCH.load(AOrdering::Acquire);
    let dur = DURABLE_EPOCH.load(AOrdering::Relaxed);
    cur.saturating_sub(dur)
}

// =============================================================================
// Allocating new EpochIds
// =============================================================================

/// Atomically allocates the next EpochId (fetch_add then +1).
///
/// # Guarantees
/// - Strictly monotonic: two concurrent calls produce distinct values.
/// - Wrapping detection: Err(EpochOverflow) if close to u64::MAX.
///
/// # Errors
/// - `ExofsError::EpochOverflow` if the counter would exceed EPOCH_WRAP_SENTINEL.
pub fn allocate_next_epoch_id() -> ExofsResult<EpochId> {
    let old = CURRENT_EPOCH.fetch_add(1, AOrdering::AcqRel);
    let new_val = old.checked_add(1).ok_or_else(|| {
        // Roll back counter: fetch_add cannot be trivially undone,
        // saturate and return an error.
        ExofsError::EpochOverflow
    })?;
    if new_val >= EPOCH_WRAP_SENTINEL {
        // Virtually impossible in production (2^64 epochs), but guarded.
        CURRENT_EPOCH.fetch_sub(1, AOrdering::AcqRel);
        return Err(ExofsError::EpochOverflow);
    }
    Ok(EpochId(new_val))
}

/// Confirms that an epoch is now durable (after all 3 NVMe barriers).
///
/// Updates DURABLE_EPOCH and increments COMMIT_SEQUENCE.
/// Does not advance if `epoch` <= current DURABLE_EPOCH (idempotent).
pub fn mark_epoch_durable(epoch: EpochId) {
    let _ = DURABLE_EPOCH.fetch_update(AOrdering::AcqRel, AOrdering::Acquire, |old| {
        if epoch.0 > old {
            Some(epoch.0)
        } else {
            None
        }
    });
    COMMIT_SEQUENCE.fetch_add(1, AOrdering::Relaxed);
}

// =============================================================================
// Recovery
// =============================================================================

/// Forces the current EpochId from a value read on disk (boot recovery).
///
/// Advances forward only — if `new_id` <= current, the call has no effect.
/// The next allocate_next_epoch_id() will return new_id + 1.
///
/// Must be called BEFORE any allocate_next_epoch_id() in the boot sequence.
pub fn set_epoch_id_from_recovery(new_id: EpochId) {
    // Invalid value: force the minimum viable epoch.
    let target = if new_id.0 == 0 {
        EPOCH_FIRST.0
    } else {
        new_id.0
    };
    let _ = CURRENT_EPOCH.fetch_update(AOrdering::AcqRel, AOrdering::Acquire, |old| {
        if target > old {
            Some(target)
        } else {
            None
        }
    });
    let _ = DURABLE_EPOCH.fetch_update(AOrdering::AcqRel, AOrdering::Acquire, |old| {
        if target > old {
            Some(target)
        } else {
            None
        }
    });
}

// =============================================================================
// Predicates and comparisons
// =============================================================================

/// True if `candidate` is strictly in the future (> current in-memory epoch).
#[inline]
pub fn is_future_epoch(candidate: EpochId) -> bool {
    candidate.0 > CURRENT_EPOCH.load(AOrdering::Relaxed)
}

/// True if `candidate` is within the grace window [current - window, current].
///
/// Used by GC to determine whether an epoch is still "protected".
#[inline]
pub fn epoch_within_grace(candidate: EpochId, window: u64) -> bool {
    if candidate.0 == 0 {
        return false;
    }
    let cur = CURRENT_EPOCH.load(AOrdering::Relaxed);
    candidate.0 <= cur && cur.saturating_sub(candidate.0) <= window
}

/// True if `candidate` is collectable (age >= `min_age_epochs`).
#[inline]
pub fn epoch_is_old_enough(candidate: EpochId, min_age_epochs: u64) -> bool {
    if candidate.0 == 0 {
        return false;
    }
    let cur = CURRENT_EPOCH.load(AOrdering::Relaxed);
    cur.saturating_sub(candidate.0) >= min_age_epochs
}

/// Distance between two EpochIds (saturated to 0 if reversed order).
#[inline]
pub fn epoch_distance(from: EpochId, to: EpochId) -> u64 {
    to.0.saturating_sub(from.0)
}

/// Returns the max of two EpochIds.
#[inline]
pub fn epoch_max(a: EpochId, b: EpochId) -> EpochId {
    if a.0 >= b.0 {
        a
    } else {
        b
    }
}

/// Returns the min of two EpochIds.
#[inline]
pub fn epoch_min(a: EpochId, b: EpochId) -> EpochId {
    if a.0 <= b.0 {
        a
    } else {
        b
    }
}

/// Ordinal comparison between two EpochIds.
#[inline]
pub fn epoch_cmp(a: EpochId, b: EpochId) -> Ordering {
    a.0.cmp(&b.0)
}

/// True if `a` is strictly before `b`.
#[inline]
pub fn epoch_before(a: EpochId, b: EpochId) -> bool {
    a.0 < b.0
}

/// True if `a` is strictly after `b`.
#[inline]
pub fn epoch_after(a: EpochId, b: EpochId) -> bool {
    a.0 > b.0
}

// =============================================================================
// Trait EpochIdExt — production utility methods
// =============================================================================

/// Extension trait on EpochId — production utility methods.
pub trait EpochIdExt: Sized {
    /// Next epoch or Err(EpochOverflow).
    fn next(self) -> ExofsResult<Self>;
    /// Previous epoch or None if already at 0.
    fn prev(self) -> Option<Self>;
    /// True if this epoch is persisted on disk.
    fn is_durable(self) -> bool;
    /// True if this epoch is invalid (0).
    fn is_invalid(self) -> bool;
    /// True if this epoch is within the default GC window.
    fn is_gc_eligible(self) -> bool;
    /// Compares against the current in-memory epoch.
    fn compare_to_current(self) -> Ordering;
    /// True if this epoch is within the `[current-w, current]` window.
    fn within_grace(self, window: u64) -> bool;
}

impl EpochIdExt for EpochId {
    #[inline]
    fn next(self) -> ExofsResult<Self> {
        let v = self.0.checked_add(1).ok_or(ExofsError::EpochOverflow)?;
        if v >= EPOCH_WRAP_SENTINEL {
            return Err(ExofsError::EpochOverflow);
        }
        Ok(EpochId(v))
    }

    #[inline]
    fn prev(self) -> Option<Self> {
        if self.0 == 0 {
            None
        } else {
            Some(EpochId(self.0 - 1))
        }
    }

    #[inline]
    fn is_durable(self) -> bool {
        self.0 != 0 && self.0 <= DURABLE_EPOCH.load(AOrdering::Relaxed)
    }

    #[inline]
    fn is_invalid(self) -> bool {
        self.0 == 0
    }

    #[inline]
    fn is_gc_eligible(self) -> bool {
        epoch_is_old_enough(self, DEFAULT_GC_GRACE_WINDOW)
    }

    #[inline]
    fn compare_to_current(self) -> Ordering {
        let cur = CURRENT_EPOCH.load(AOrdering::Relaxed);
        self.0.cmp(&cur)
    }

    #[inline]
    fn within_grace(self, window: u64) -> bool {
        epoch_within_grace(self, window)
    }
}

// =============================================================================
// Epoch range: EpochRange
// =============================================================================

/// Represents a [start, end) range of EpochIds.
///
/// Used by GC to describe the collection window,
/// and by recovery to identify the sequence of valid epochs.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct EpochRange {
    /// First inclusive epoch (>=).
    pub start: EpochId,
    /// First exclusive epoch (<).
    pub end: EpochId,
}

impl EpochRange {
    /// Creates a [start, end) range.
    ///
    /// Returns None if start > end (invalid range).
    pub fn new(start: EpochId, end: EpochId) -> Option<Self> {
        if start.0 > end.0 {
            return None;
        }
        Some(Self { start, end })
    }

    /// Empty range (start == end).
    pub fn empty() -> Self {
        Self {
            start: EPOCH_INVALID,
            end: EPOCH_INVALID,
        }
    }

    /// True if the range is empty (no epochs to process).
    #[inline]
    pub fn is_empty(self) -> bool {
        self.start.0 >= self.end.0
    }

    /// Number of epochs in the range.
    #[inline]
    pub fn len(self) -> u64 {
        self.end.0.saturating_sub(self.start.0)
    }

    /// True if `epoch` is in [start, end).
    #[inline]
    pub fn contains(self, epoch: EpochId) -> bool {
        epoch.0 >= self.start.0 && epoch.0 < self.end.0
    }

    /// Returns the overlap of two ranges, or None if disjoint.
    pub fn intersect(self, other: Self) -> Option<Self> {
        let s = epoch_max(self.start, other.start);
        let e = epoch_min(self.end, other.end);
        if s.0 < e.0 {
            Some(Self { start: s, end: e })
        } else {
            None
        }
    }

    /// Iterates over all EpochIds in the range (iterative, non-recursive).
    ///
    /// RULE RECUR-01: explicit iteration, never recursive.
    pub fn iter(self) -> EpochRangeIter {
        EpochRangeIter {
            current: self.start,
            end: self.end,
        }
    }
}

/// Iterator over an EpochRange.
pub struct EpochRangeIter {
    current: EpochId,
    end: EpochId,
}

impl Iterator for EpochRangeIter {
    type Item = EpochId;

    fn next(&mut self) -> Option<Self::Item> {
        if self.current.0 >= self.end.0 {
            return None;
        }
        let val = self.current;
        self.current = EpochId(self.current.0.saturating_add(1));
        Some(val)
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        let rem = self.end.0.saturating_sub(self.current.0) as usize;
        (rem, Some(rem))
    }
}

// =============================================================================
// Structural validation
// =============================================================================

/// Validates an EpochId read from disk (rule ONDISK-01).
///
/// A valid on-disk epoch:
/// 1. Is not 0 (EPOCH_INVALID).
/// 2. Is not strictly greater than current + 1 (no future jump).
pub fn validate_epoch_id_from_disk(candidate: EpochId) -> ExofsResult<()> {
    if candidate.0 == 0 {
        return Err(ExofsError::InvalidEpochId);
    }
    let cur = CURRENT_EPOCH.load(AOrdering::Relaxed);
    // +1 tolerance for a partially persisted commit.
    let max_allowed = cur.saturating_add(1);
    if candidate.0 > max_allowed && cur != 0 {
        return Err(ExofsError::FutureEpoch);
    }
    Ok(())
}

/// Validates that a sequence of EpochIds is strictly increasing.
///
/// Precondition: used during recovery to verify the epoch chain.
/// RULE RECUR-01: linear iteration, no recursion.
pub fn validate_epoch_sequence(ids: &[EpochId]) -> ExofsResult<()> {
    if ids.len() < 2 {
        return Ok(());
    }
    let mut prev = ids[0];
    for &cur in &ids[1..] {
        if cur.0 <= prev.0 {
            return Err(ExofsError::EpochSequenceViolation);
        }
        prev = cur;
    }
    Ok(())
}

// =============================================================================
// State snapshot (observability / diagnostics)
// =============================================================================

/// Consistent snapshot of the epoch counter state.
#[derive(Copy, Clone, Debug)]
pub struct EpochCounterSnapshot {
    /// Current in-memory epoch (not necessarily on disk).
    pub current: EpochId,
    /// Most recent epoch provably on disk.
    pub durable: EpochId,
    /// Number of in-flight epochs (current - durable).
    pub in_flight: u64,
    /// Commit sequence number.
    pub commit_seq: u64,
    /// True if the counter is close to wrapping.
    pub near_wrap: bool,
}

impl EpochCounterSnapshot {
    /// Takes an atomically consistent snapshot.
    pub fn take() -> Self {
        let current = CURRENT_EPOCH.load(AOrdering::Acquire);
        let durable = DURABLE_EPOCH.load(AOrdering::Relaxed);
        let commit_seq = COMMIT_SEQUENCE.load(AOrdering::Relaxed);
        EpochCounterSnapshot {
            current: EpochId(current),
            durable: EpochId(durable),
            in_flight: current.saturating_sub(durable),
            commit_seq,
            near_wrap: current >= EPOCH_WRAP_SENTINEL,
        }
    }

    /// True if the volume is in healthy epoch state (in_flight <= threshold).
    #[inline]
    pub fn is_healthy(&self) -> bool {
        self.in_flight <= EPOCH_WRITEBACK_MAX_PENDING
    }
}

impl fmt::Display for EpochCounterSnapshot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "EpochCounter{{ current={}, durable={}, in_flight={}, commits={}{} }}",
            self.current.0,
            self.durable.0,
            self.in_flight,
            self.commit_seq,
            if self.near_wrap { " NEAR_WRAP!" } else { "" },
        )
    }
}
