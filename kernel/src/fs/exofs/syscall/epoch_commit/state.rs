//! The epoch of now, and the lock of a commit.

use super::super::task_lock::TaskLock;
use core::sync::atomic::{AtomicU64, Ordering};

// ─────────────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
use crate::fs::exofs::test_support::TestUnwrapExt;

// ─────────────────────────────────────────────────────────────────────────────
// Global state of the current epoch
// ─────────────────────────────────────────────────────────────────────────────

static CURRENT_EPOCH: AtomicU64 = AtomicU64::new(1);
/// Right to commit, held by one task at a time.
pub(super) static COMMIT_LOCK: TaskLock = TaskLock::new();
pub(super) static LAST_COMMITTED_SLOT: AtomicU64 = AtomicU64::new(0);

/// Returns the current epoch.
pub fn current_epoch() -> u64 {
    CURRENT_EPOCH.load(Ordering::Acquire)
}

/// Restores the current epoch from recovery or a validated superblock.
pub fn set_current_epoch(epoch: u64) {
    let normalized = if epoch == 0 { 1 } else { epoch };
    CURRENT_EPOCH.store(normalized, Ordering::Release);
}

/// Restores the last committed slot offset from boot recovery.
pub fn set_last_committed_slot(offset: u64) {
    LAST_COMMITTED_SLOT.store(offset, Ordering::Release);
}

/// Returns true if a commit is in progress.
#[cfg(test)]
pub fn commit_in_progress() -> bool {
    COMMIT_LOCK.is_locked()
}

// ─────────────────────────────────────────────────────────────────────────────
// Additional helpers
// ─────────────────────────────────────────────────────────────────────────────

/// Forces advancing the epoch without a full commit (unsafe admin).
#[cfg(test)]
pub fn force_advance_epoch() -> u64 {
    let cur = CURRENT_EPOCH.fetch_add(1, Ordering::Release);
    cur.wrapping_add(1)
}

/// Resets the epoch to 1 (useful in tests).
#[cfg(test)]
pub fn reset_epoch_counter() {
    CURRENT_EPOCH.store(1, Ordering::Release);
    LAST_COMMITTED_SLOT.store(0, Ordering::Release);
}
