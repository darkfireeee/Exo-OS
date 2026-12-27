//! Unit tests of commits.

use super::super::object_store;
use crate::fs::exofs::core::{ExofsError, ExofsResult};

// ─────────────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
use crate::fs::exofs::test_support::TestUnwrapExt;
use super::commit::{EPOCH_HDR_SIZE, EpochCommitResult, commit_and_wait, commit_current_epoch};
#[cfg(test)]
use super::journal::epoch_journal_exists;
use super::journal::EpochJournalHeader;
#[cfg(test)]
use super::state::commit_in_progress;
#[cfg(test)]
use super::state::reset_epoch_counter;
use super::state::{COMMIT_LOCK, current_epoch};

/// A commit held by another task during `naps` waits of `commit_and_wait`.
fn wait_for_a_long_commit(naps: u32, moving: bool) -> ExofsResult<EpochCommitResult> {
    let guard = COMMIT_LOCK.lock();
    let waiting = std::thread::spawn(commit_and_wait);
    for _ in 0..naps {
        std::thread::sleep(std::time::Duration::from_millis(4));
        if moving {
            object_store::maybe_yield_io();
        }
    }
    drop(guard);
    waiting.join().unwrap()
}

#[test]
fn a_slow_commit_is_waited_for_as_long_as_it_moves() {
    // More than three times the longest wait without progress.
    let result = wait_for_a_long_commit(1_800, true);
    assert!(!matches!(result, Err(ExofsError::CommitInProgress)));
}

#[test]
fn a_stuck_commit_is_not_waited_for_forever() {
    let result = wait_for_a_long_commit(1_800, false);
    assert!(matches!(result, Err(ExofsError::CommitInProgress)));
}

fn clean() {
    reset_epoch_counter();
}

#[test]
fn test_epoch_journal_header_size() {
    assert_eq!(core::mem::size_of::<EpochJournalHeader>(), EPOCH_HDR_SIZE);
}

#[test]
fn test_initial_epoch_is_one() {
    clean();
    assert_eq!(current_epoch(), 1);
}

#[test]
fn test_commit_idle_initially() {
    assert!(!commit_in_progress());
}

#[test]
fn test_commit_advances_epoch() {
    clean();
    assert_eq!(commit_current_epoch().test_unwrap().new_epoch, 2);
}

#[test]
fn test_epoch_journal_not_exists_initially() {
    assert!(!epoch_journal_exists(0xFFFF_FFFF));
}
