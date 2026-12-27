//! Unit tests of commits.

use super::super::object_store;
use super::super::validation::EFAULT;
use crate::fs::exofs::core::{ExofsError, ExofsResult};

// ─────────────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
use crate::fs::exofs::test_support::TestUnwrapExt;
use super::commit::{
    EPOCH_HDR_SIZE, EpochCommitArgs, EpochCommitResult, commit_and_wait, do_commit, epoch_flags,
    sys_exofs_epoch_commit,
};
#[cfg(test)]
use super::journal::epoch_journal_exists;
use super::journal::EpochJournalHeader;
#[cfg(test)]
use super::state::commit_in_progress;
#[cfg(test)]
use super::state::force_advance_epoch;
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
fn test_epoch_commit_args_size() {
    assert_eq!(core::mem::size_of::<EpochCommitArgs>(), 32);
}

#[test]
fn test_epoch_commit_result_size() {
    assert_eq!(core::mem::size_of::<EpochCommitResult>(), 40);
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
    let args = EpochCommitArgs {
        flags: 0,
        _pad: 0,
        epoch_id: 1,
        checksum: 0,
        hints: 0,
    };
    let res = do_commit(&args).test_unwrap();
    assert_eq!(res.sealed_epoch, 1);
    assert_eq!(res.new_epoch, 2);
}

#[test]
fn test_commit_no_advance() {
    clean();
    let args = EpochCommitArgs {
        flags: epoch_flags::NO_ADVANCE,
        _pad: 0,
        epoch_id: 1,
        checksum: 0,
        hints: 0,
    };
    let res = do_commit(&args).test_unwrap();
    assert_eq!(res.new_epoch, res.sealed_epoch);
}

#[test]
fn test_commit_wrong_epoch_no_force() {
    clean();
    let args = EpochCommitArgs {
        flags: 0,
        _pad: 0,
        epoch_id: 99,
        checksum: 0,
        hints: 0,
    };
    assert!(matches!(do_commit(&args), Err(ExofsError::NoValidEpoch)));
}

#[test]
fn test_commit_wrong_epoch_with_force() {
    clean();
    let args = EpochCommitArgs {
        flags: epoch_flags::FORCE,
        _pad: 0,
        epoch_id: 99,
        checksum: 0,
        hints: 0,
    };
    let r = do_commit(&args);
    match r {
        Ok(_) | Err(ExofsError::GcQueueFull) => {}
        Err(e) => panic!("unexpected {:?}", e),
    }
}

#[test]
fn test_commit_invalid_flags() {
    let args = EpochCommitArgs {
        flags: 0xDEAD,
        _pad: 0,
        epoch_id: 0,
        checksum: 0,
        hints: 0,
    };
    assert!(matches!(do_commit(&args), Err(ExofsError::InvalidArgument)));
}

#[test]
fn test_sys_null_args() {
    assert_eq!(sys_exofs_epoch_commit(0, 0, 0, 0, 0, 0), EFAULT);
}

#[test]
fn test_force_advance() {
    clean();
    let e = force_advance_epoch();
    assert!(e >= 2);
}

#[test]
fn test_epoch_journal_not_exists_initially() {
    assert!(!epoch_journal_exists(0xFFFF_FFFF));
}
