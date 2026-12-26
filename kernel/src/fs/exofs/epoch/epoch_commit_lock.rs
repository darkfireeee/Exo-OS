// kernel/src/fs/exofs/epoch/epoch_commit_lock.rs
//
// ═══════════════════════════════════════════════════════════════════════════════
// EPOCH_COMMIT_LOCK — single lock serializing epoch commits
// Ring 0 · no_std · Exo-OS
// ═══════════════════════════════════════════════════════════════════════════════
//
// RULE EPOCH-03 : EPOCH_COMMIT_LOCK = mandatory SpinLock — only one commit at a time.
// RULE DEAD-01  : GC NEVER acquires this lock — guaranteed deadlock otherwise.
// RULE LOCK-07  : This lock sits at the highest level of the fs/ hierarchy.

use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use crate::fs::exofs::core::{EpochId, ExofsError, ExofsResult};
use crate::scheduler::sync::spinlock::SpinLock;

// =============================================================================
// Constants
// =============================================================================

/// Size of the circular history of recent commits.
const COMMIT_HISTORY_SIZE: usize = 32;

// =============================================================================
// EpochCommitState — internal state protected by EPOCH_COMMIT_LOCK
// =============================================================================

/// Status of a commit in history.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum CommitStatus {
    /// Commit succeeded.
    Success = 0,
    /// Commit aborted (I/O error or lock already held).
    Aborted = 1,
    /// Partial commit (missing barrier — CRITICAL).
    Partial = 2,
}

/// Entry in the commit history.
#[derive(Copy, Clone, Debug)]
pub struct CommitHistoryEntry {
    /// Committed epoch.
    pub epoch_id: EpochId,
    /// TSC timestamp of commit start.
    pub started_at: u64,
    /// Commit duration in TSC cycles.
    pub duration_cyc: u64,
    /// Number of committed objects.
    pub object_count: u32,
    /// Commit status.
    pub status: CommitStatus,
}

impl CommitHistoryEntry {
    const fn empty() -> Self {
        CommitHistoryEntry {
            epoch_id: EpochId(0),
            started_at: 0,
            duration_cyc: 0,
            object_count: 0,
            status: CommitStatus::Aborted,
        }
    }
}

/// Internal state of the commit protocol, protected by EPOCH_COMMIT_LOCK.
pub struct EpochCommitState {
    /// Current commit sequence number (incremented on each acquisition).
    pub commit_seq: u64,
    /// Total successful commits.
    pub total_commits: u64,
    /// Total aborted commits.
    pub aborted_commits: u64,
    /// Total partial commits (CRITICAL — must stay 0 in production).
    pub partial_commits: u64,
    /// EpochId of the last successful commit.
    pub last_epoch: EpochId,
    /// TSC of the last successful commit.
    pub last_commit_tsc: u64,
    /// Circular history of recent commits.
    history: [CommitHistoryEntry; COMMIT_HISTORY_SIZE],
    /// Write index into the history buffer.
    history_head: usize,
}

impl EpochCommitState {
    pub const fn new() -> Self {
        EpochCommitState {
            commit_seq: 0,
            total_commits: 0,
            aborted_commits: 0,
            partial_commits: 0,
            last_epoch: EpochId(0),
            last_commit_tsc: 0,
            history: [CommitHistoryEntry::empty(); COMMIT_HISTORY_SIZE],
            history_head: 0,
        }
    }
}

// =============================================================================
// Global Epoch commit lock
// =============================================================================

/// Global lock serializing epoch commits.
///
/// # RULE EPOCH-03
/// Only one Epoch commit at a time. This lock is held solely
/// during the 3 phases of the commit protocol.
///
/// # RULE DEAD-01
/// FORBIDDEN to acquire from the GC thread — guaranteed deadlock.
///
/// # RULE LOCK-07
/// This lock sits at the HIGHEST level of the fs/ hierarchy.
/// Never acquired under any finer-grained fs/ lock.
pub static EPOCH_COMMIT_LOCK: SpinLock<EpochCommitState> = SpinLock::new(EpochCommitState::new());

/// Fast (atomic) indicator that a commit is in progress.
///
/// Allows GC to detect an ongoing commit WITHOUT acquiring the lock
/// (read-only, read-after-write synchronized by the SpinLock).
static COMMIT_IN_PROGRESS: AtomicBool = AtomicBool::new(false);

/// Number of rejected lock acquisition attempts (contention monitoring).
static LOCK_CONTENTION_COUNT: AtomicU64 = AtomicU64::new(0);

// =============================================================================
// Public lock API
// =============================================================================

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
            LOCK_CONTENTION_COUNT.fetch_add(1, Ordering::Relaxed);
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
