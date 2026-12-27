//! epoch_commit — SYS_EXOFS_EPOCH_COMMIT (518)
//!
//! Commits an ExoFS epoch: seals the journal, advances the counter,
//! invalidates stale cache entries.
//! RECUR-01 / OOM-02 / ARITH-02.

mod commit;
mod journal;
mod save_set;
mod slots;
mod state;
#[cfg(test)]
mod tests;

pub use commit::{
    EPOCH_HDR_SIZE, EPOCH_MAGIC, EPOCH_MAX_ENTRIES, EPOCH_VERSION, EpochCommitArgs,
    EpochCommitResult, commit_and_wait, commit_current_epoch, epoch_flags, sys_exofs_epoch_commit,
};
pub(crate) use commit::do_commit;
pub use journal::{EpochJournalEntry, EpochJournalHeader};
#[cfg(test)]
pub use journal::epoch_journal_exists;
pub(crate) use journal::{epoch_root_blob_id, is_recent_record, journal_blob_id};
pub(crate) use slots::{
    SlotReadOutcome, free_epoch_blob_pair, protected_blob_epochs_from_slots, read_all_epoch_slots,
};
pub use state::{current_epoch, set_current_epoch, set_last_committed_slot};
#[cfg(test)]
pub use state::commit_in_progress;
#[cfg(test)]
pub use state::force_advance_epoch;
#[cfg(test)]
pub use state::reset_epoch_counter;
