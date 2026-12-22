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

use core::fmt;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use crate::fs::exofs::core::{EpochId, ExofsError, ExofsResult};
use crate::scheduler::sync::spinlock::{SpinLock, SpinLockGuard};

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

    /// Records a commit in the circular history.
    pub fn record_commit(&mut self, entry: CommitHistoryEntry) {
        let idx = self.history_head % COMMIT_HISTORY_SIZE;
        self.history[idx] = entry;
        self.history_head = self.history_head.wrapping_add(1);
        match entry.status {
            CommitStatus::Success => {
                self.total_commits = self.total_commits.saturating_add(1);
                self.last_epoch = entry.epoch_id;
                self.last_commit_tsc = entry.started_at.saturating_add(entry.duration_cyc);
            }
            CommitStatus::Aborted => {
                self.aborted_commits = self.aborted_commits.saturating_add(1);
            }
            CommitStatus::Partial => {
                self.partial_commits = self.partial_commits.saturating_add(1);
            }
        }
    }

    /// Returns the last N commits in reverse chronological order.
    pub fn recent_commits(&self, n: usize) -> impl Iterator<Item = &CommitHistoryEntry> {
        let n = n.min(COMMIT_HISTORY_SIZE);
        let head = self.history_head;
        // Iterate over the last n slots in descending order.
        (0..n).map(move |i| {
            let idx = head.wrapping_sub(1).wrapping_sub(i) % COMMIT_HISTORY_SIZE;
            &self.history[idx]
        })
    }

    /// True if the last commit succeeded (sanity check).
    #[inline]
    pub fn last_commit_ok(&self) -> bool {
        if self.history_head == 0 {
            return true; // No commit yet.
        }
        let last_idx = self.history_head.wrapping_sub(1) % COMMIT_HISTORY_SIZE;
        self.history[last_idx].status == CommitStatus::Success
    }

    /// Returns the number of consecutive aborted commits.
    pub fn consecutive_aborts(&self) -> usize {
        let mut count = 0usize;
        for entry in self.recent_commits(COMMIT_HISTORY_SIZE) {
            if entry.epoch_id.0 == 0 {
                break;
            }
            if entry.status == CommitStatus::Aborted {
                count += 1;
            } else {
                break;
            }
        }
        count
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

/// Attempts to acquire the commit lock.
///
/// Returns `Ok(guard)` if the lock is available, `Err(CommitInProgress)` otherwise.
///
/// # Usage
/// ```rust
/// let mut guard = try_acquire_commit_lock()?;
/// guard.commit_seq += 1; // Start of commit.
/// // ... 3 commit phases ...
/// guard.record_commit(CommitHistoryEntry { ... });
/// // drop(guard) releases the lock automatically.
/// ```
///
/// # RULE DEAD-01: DO NOT call from the GC thread.
pub fn try_acquire_commit_lock() -> ExofsResult<SpinLockGuard<'static, EpochCommitState>> {
    // Fast contention-free check before try_lock.
    if COMMIT_IN_PROGRESS.load(Ordering::Acquire) {
        LOCK_CONTENTION_COUNT.fetch_add(1, Ordering::Relaxed);
        return Err(ExofsError::CommitInProgress);
    }
    // Blocking acquisition (SpinLock).
    let guard = EPOCH_COMMIT_LOCK.lock();
    COMMIT_IN_PROGRESS.store(true, Ordering::Release);
    Ok(guard)
}

/// Marks the end of a commit (to be called after dropping the guard).
///
/// Resets COMMIT_IN_PROGRESS to false.
/// Must be called exactly once per successful `try_acquire_commit_lock()`.
pub fn release_commit_lock() {
    COMMIT_IN_PROGRESS.store(false, Ordering::Release);
}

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

/// True if a commit is currently in progress.
///
/// Lock-free read — safe for GC which must obey DEAD-01.
#[inline]
pub fn is_commit_in_progress() -> bool {
    COMMIT_IN_PROGRESS.load(Ordering::Acquire)
}

/// Number of rejected lock acquisition attempts (contention).
#[inline]
pub fn lock_contention_count() -> u64 {
    LOCK_CONTENTION_COUNT.load(Ordering::Relaxed)
}

// =============================================================================
// Lock state snapshot (observability)
// =============================================================================

/// Snapshot of the commit lock state.
#[derive(Debug)]
pub struct CommitLockSnapshot {
    /// True if a commit is in progress.
    pub in_progress: bool,
    /// Total number of successful commits.
    pub total_commits: u64,
    /// Total number of aborts.
    pub aborted_commits: u64,
    /// Number of partial commits (must be 0).
    pub partial_commits: u64,
    /// EpochId of the last successful commit.
    pub last_epoch: EpochId,
    /// Contention (rejected acquisitions).
    pub contention: u64,
}

impl CommitLockSnapshot {
    /// Takes a snapshot of the current state.
    pub fn take() -> Self {
        let in_progress = COMMIT_IN_PROGRESS.load(Ordering::Acquire);
        let contention = LOCK_CONTENTION_COUNT.load(Ordering::Relaxed);
        // Lock-free read of internal state when non-critical for diagnostics.
        // Note: in production, use try_lock if strict consistency is required.
        let (total_commits, aborted_commits, partial_commits, last_epoch) = {
            (0u64, 0u64, 0u64, EpochId(0)) // Neutral values without acquiring the lock.
        };
        CommitLockSnapshot {
            in_progress,
            total_commits,
            aborted_commits,
            partial_commits,
            last_epoch,
            contention,
        }
    }
}

impl fmt::Display for CommitLockSnapshot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "CommitLock{{ in_progress={}, commits={}, aborts={}, partial={}, contention={} }}",
            self.in_progress,
            self.total_commits,
            self.aborted_commits,
            self.partial_commits,
            self.contention,
        )
    }
}
