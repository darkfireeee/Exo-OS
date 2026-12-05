// kernel/src/fs/exofs/epoch/epoch_pin.rs
//
// =============================================================================
// Epoch Pinning — prevents GC from collecting objects of an epoch
// Ring 0 · no_std · Exo-OS
// =============================================================================
//
// An EpochPin is a guard acquired before reading objects from a past epoch
// (snapshot, audit, export). While the pin is held, GC cannot free
// blocks belonging to that epoch.
//
// RULE DEAD-01 : GC checks the pin table WITHOUT holding EPOCH_COMMIT_LOCK.
// RULE LOCK-04 : EpochPinTable protected by a lightweight SpinLock.
// RULE ARITH-02: saturating_sub to decrement ref_count.
// RULE OOM-02  : static allocation (fixed array, no Vec).

use core::fmt;
use core::sync::atomic::{AtomicU64, Ordering};

use crate::fs::exofs::core::{EpochId, ExofsError, ExofsResult};
use crate::fs::exofs::epoch::epoch_stats::EPOCH_STATS;
use crate::scheduler::sync::spinlock::SpinLock;

// =============================================================================
// Constants
// =============================================================================

/// Maximum number of simultaneous pins.
pub const MAX_EPOCH_PINS: usize = 64;

/// Sentinel indicating a free slot.
const SLOT_FREE: u64 = 0;

// =============================================================================
// PinEntry — entry in the pin table
// =============================================================================

/// Reason for acquiring a pin.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum PinReason {
    /// Pin acquired for a snapshot.
    Snapshot = 0,
    /// Pin acquired for an audit read.
    Audit = 1,
    /// Pin acquired for an export.
    Export = 2,
    /// Pin acquired for replication.
    Replica = 3,
    /// Internal use.
    Internal = 255,
}

impl fmt::Display for PinReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Snapshot => write!(f, "snapshot"),
            Self::Audit => write!(f, "audit"),
            Self::Export => write!(f, "export"),
            Self::Replica => write!(f, "replica"),
            Self::Internal => write!(f, "internal"),
        }
    }
}

/// Entry in the active pins table.
#[derive(Copy, Clone, Debug)]
struct PinEntry {
    /// Pinned EpochId (0 = free slot, see SLOT_FREE).
    epoch_id: u64,
    /// Reference count on this pin.
    ref_count: u32,
    /// Pinner identification token (snapshot_id, PID, etc.).
    owner: u32,
    /// Pin reason.
    reason: PinReason,
    /// Acquisition timestamp (TSC).
    acquired_at: u64,
}

impl PinEntry {
    const fn empty() -> Self {
        Self {
            epoch_id: SLOT_FREE,
            ref_count: 0,
            owner: 0,
            reason: PinReason::Internal,
            acquired_at: 0,
        }
    }

    #[inline]
    fn is_free(self) -> bool {
        self.epoch_id == SLOT_FREE
    }
}

// =============================================================================
// PinTableInner — internal table state
// =============================================================================

struct PinTableInner {
    entries: [PinEntry; MAX_EPOCH_PINS],
    /// Number of occupied slots.
    count: usize,
    /// Total pins acquired since boot.
    total_acquired: u64,
    /// Total pins released since boot.
    total_released: u64,
    /// Peak concurrent pins.
    peak_concurrent: u64,
}

impl PinTableInner {
    const fn new() -> Self {
        Self {
            entries: [PinEntry::empty(); MAX_EPOCH_PINS],
            count: 0,
            total_acquired: 0,
            total_released: 0,
            peak_concurrent: 0,
        }
    }

    /// Acquires a pin for the given epoch and owner.
    ///
    /// Returns the allocated slot index.
    fn pin(
        &mut self,
        epoch_id: EpochId,
        owner: u32,
        reason: PinReason,
        acquired_at: u64,
    ) -> ExofsResult<usize> {
        if epoch_id.0 == SLOT_FREE {
            return Err(ExofsError::InvalidPin);
        }
        // First search for an already occupied slot with the same (epoch_id, owner).
        for (i, entry) in self.entries.iter_mut().enumerate() {
            if !entry.is_free() && entry.epoch_id == epoch_id.0 && entry.owner == owner {
                entry.ref_count = entry.ref_count.saturating_add(1);
                return Ok(i);
            }
        }
        // Search for a free slot.
        for (i, entry) in self.entries.iter_mut().enumerate() {
            if entry.is_free() {
                *entry = PinEntry {
                    epoch_id: epoch_id.0,
                    ref_count: 1,
                    owner,
                    reason,
                    acquired_at,
                };
                self.count = self.count.saturating_add(1);
                self.total_acquired = self.total_acquired.saturating_add(1);
                if self.count as u64 > self.peak_concurrent {
                    self.peak_concurrent = self.count as u64;
                }
                return Ok(i);
            }
        }
        Err(ExofsError::TooManyPins)
    }

    /// Releases a pin by slot index.
    fn unpin(&mut self, slot: usize) -> ExofsResult<()> {
        if slot >= MAX_EPOCH_PINS {
            return Err(ExofsError::InvalidPin);
        }
        let entry = &mut self.entries[slot];
        if entry.is_free() {
            return Err(ExofsError::InvalidPin);
        }
        entry.ref_count = entry.ref_count.saturating_sub(1);
        if entry.ref_count == 0 {
            *entry = PinEntry::empty();
            self.count = self.count.saturating_sub(1);
            self.total_released = self.total_released.saturating_add(1);
        }
        Ok(())
    }

    /// Minimum pinned epoch (for GC — do not collect < this value).
    fn oldest_pinned_epoch(&self) -> Option<EpochId> {
        // RULE RECUR-01: linear iteration.
        let mut min_epoch: Option<u64> = None;
        for entry in &self.entries {
            if !entry.is_free() {
                min_epoch = Some(match min_epoch {
                    None => entry.epoch_id,
                    Some(prev) => prev.min(entry.epoch_id),
                });
            }
        }
        min_epoch.map(EpochId)
    }

    /// True if the epoch is currently pinned.
    fn is_pinned(&self, epoch_id: EpochId) -> bool {
        self.entries
            .iter()
            .any(|e| !e.is_free() && e.epoch_id == epoch_id.0)
    }

    /// Number of active pins.
    #[inline]
    fn active_count(&self) -> usize {
        self.count
    }

    /// Returns a metrics snapshot.
    fn stats_snapshot(&self) -> PinTableStats {
        PinTableStats {
            active_pins: self.count as u64,
            peak_concurrent: self.peak_concurrent,
            total_acquired: self.total_acquired,
            total_released: self.total_released,
            oldest_pinned: self.oldest_pinned_epoch(),
        }
    }
}

// =============================================================================
// Global singleton
// =============================================================================

static EPOCH_PIN_TABLE: SpinLock<PinTableInner> = SpinLock::new(PinTableInner::new());

/// Global counter of acquired pins (lock-free readable for monitoring).
static GLOBAL_PIN_COUNT: AtomicU64 = AtomicU64::new(0);

// =============================================================================
// EpochPin — RAII guard
// =============================================================================

/// RAII guard: pins an epoch for the lifetime of this object.
///
/// When the EpochPin is dropped, the epoch is automatically unpinned.
pub struct EpochPin {
    epoch_id: EpochId,
    slot: usize,
    owner: u32,
    reason: PinReason,
}

impl EpochPin {
    /// Pins the given epoch and returns an RAII guard.
    ///
    /// # Errors
    /// - `ExofsError::TooManyPins` if the table is full.
    /// - `ExofsError::InvalidPin` if epoch_id == 0.
    pub fn acquire(epoch_id: EpochId, owner: u32) -> ExofsResult<Self> {
        Self::acquire_with_reason(epoch_id, owner, PinReason::Internal, 0)
    }

    /// Pins with an explicit reason and timestamp.
    pub fn acquire_with_reason(
        epoch_id: EpochId,
        owner: u32,
        reason: PinReason,
        acquired_at: u64,
    ) -> ExofsResult<Self> {
        let mut table = EPOCH_PIN_TABLE.lock();
        let slot = table
            .pin(epoch_id, owner, reason, acquired_at)
            .map_err(|e| {
                EPOCH_STATS.inc_pins_failed();
                e
            })?;
        GLOBAL_PIN_COUNT.fetch_add(1, Ordering::Relaxed);
        EPOCH_STATS.inc_pins_acquired();
        let cur = table.active_count() as u64;
        EPOCH_STATS.update_pin_max(cur);
        Ok(Self {
            epoch_id,
            slot,
            owner,
            reason,
        })
    }

    /// Returns the pinned EpochId.
    #[inline]
    pub fn epoch_id(&self) -> EpochId {
        self.epoch_id
    }

    /// Returns the pin owner.
    #[inline]
    pub fn owner(&self) -> u32 {
        self.owner
    }

    /// Returns the pin reason.
    #[inline]
    pub fn reason(&self) -> PinReason {
        self.reason
    }
}

impl Drop for EpochPin {
    fn drop(&mut self) {
        let mut table = EPOCH_PIN_TABLE.lock();
        // Error is ignored: drop cannot propagate errors.
        let _ = table.unpin(self.slot);
        GLOBAL_PIN_COUNT.fetch_sub(1, Ordering::Relaxed);
    }
}

impl fmt::Debug for EpochPin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "EpochPin{{ epoch={} owner={} reason={} slot={} }}",
            self.epoch_id.0, self.owner, self.reason, self.slot,
        )
    }
}

// =============================================================================
// PinSnapshot — point-in-time view of a pin
// =============================================================================

/// Point-in-time view of an active pin (read-only, for diagnostics).
#[derive(Copy, Clone, Debug)]
pub struct PinSnapshot {
    pub epoch_id: EpochId,
    pub owner: u32,
    pub ref_count: u32,
    pub reason: PinReason,
    pub acquired_at: u64,
}

/// Returns snapshots of all active pins.
///
/// RULE RECUR-01: linear iteration.
pub fn list_active_pins() -> alloc::vec::Vec<PinSnapshot> {
    let table = EPOCH_PIN_TABLE.lock();
    let mut result = alloc::vec::Vec::new();
    for entry in &table.entries {
        if !entry.is_free() {
            let _ = result.try_reserve(1);
            result.push(PinSnapshot {
                epoch_id: EpochId(entry.epoch_id),
                owner: entry.owner,
                ref_count: entry.ref_count,
                reason: entry.reason,
                acquired_at: entry.acquired_at,
            });
        }
    }
    result
}

// =============================================================================
// Public API for GC and scheduler
// =============================================================================

/// Returns the oldest currently pinned epoch, or `None`.
///
/// GC uses this value to avoid collecting objects created
/// in or after this epoch.
pub fn oldest_pinned_epoch() -> Option<EpochId> {
    EPOCH_PIN_TABLE.lock().oldest_pinned_epoch()
}

/// True if the given epoch is currently pinned.
pub fn is_epoch_pinned(epoch_id: EpochId) -> bool {
    EPOCH_PIN_TABLE.lock().is_pinned(epoch_id)
}

/// Number of active pins (fast read from atomic counter).
#[inline]
pub fn active_pin_count() -> u64 {
    GLOBAL_PIN_COUNT.load(Ordering::Relaxed)
}

/// Returns statistics for the pin table.
pub fn pin_table_stats() -> PinTableStats {
    EPOCH_PIN_TABLE.lock().stats_snapshot()
}

// =============================================================================
// PinTableStats — table metrics
// =============================================================================

/// Non-atomic metrics for the pin table.
#[derive(Copy, Clone, Debug)]
pub struct PinTableStats {
    /// Number of currently active pins.
    pub active_pins: u64,
    /// Peak simultaneous pins.
    pub peak_concurrent: u64,
    /// Total pins acquired since boot.
    pub total_acquired: u64,
    /// Total pins released since boot.
    pub total_released: u64,
    /// Oldest pinned epoch (None = no active pin).
    pub oldest_pinned: Option<EpochId>,
}

impl fmt::Display for PinTableStats {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "PinTable{{ active={} peak={} acq={} rel={} oldest={:?} }}",
            self.active_pins,
            self.peak_concurrent,
            self.total_acquired,
            self.total_released,
            self.oldest_pinned.map(|e| e.0),
        )
    }
}

// =============================================================================
// Validation
// =============================================================================

/// Validates that the pin table is consistent (for monitoring/asserts).
pub fn validate_pin_table() -> bool {
    let table = EPOCH_PIN_TABLE.lock();
    let active = table.entries.iter().filter(|e| !e.is_free()).count();
    // An active slot must never have epoch_id == 0.
    let no_zero = table
        .entries
        .iter()
        .filter(|e| !e.is_free())
        .all(|e| e.epoch_id != SLOT_FREE);
    active == table.count && no_zero
}
