//! One commit at a time, without holding a spinlock across the barriers of the disk.

use crate::fs::exofs::core::{ExofsError, ExofsResult};
use core::sync::atomic::{AtomicBool, Ordering};

static COMMIT_IN_PROGRESS: AtomicBool = AtomicBool::new(false);

/// RAII guard for atomic commit serialization without holding a `SpinLock`
/// (`PreemptGuard`) across slow disk barriers and superblock writes.
pub struct CommitActiveGuard;

impl CommitActiveGuard {
    /// Atomically enters the active commit state, failing immediately with
    /// `CommitInProgress` if another commit is already executing.
    pub fn try_begin() -> ExofsResult<Self> {
        if COMMIT_IN_PROGRESS
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Err(ExofsError::CommitInProgress);
        }
        crate::scheduler::sync::held::lock_acquired();
        Ok(Self)
    }
}

impl Drop for CommitActiveGuard {
    fn drop(&mut self) {
        COMMIT_IN_PROGRESS.store(false, Ordering::Release);
        crate::scheduler::sync::held::lock_released();
    }
}
