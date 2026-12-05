// kernel/src/fs/exofs/epoch/epoch_commit.rs
//
// =============================================================================
// Epoch commit protocol — 3 MANDATORY NVMe barriers
// Ring 0 · no_std · Exo-OS
// =============================================================================
//
// RULE EPOCH-01 (CRITICAL): INVIOLABLE write ordering:
//   Phase 1: write(payload) → nvme_flush()          ← BARRIER 1
//   Phase 2: write(EpochRoot) → nvme_flush()        ← BARRIER 2
//   Phase 3: write(EpochRecord→slot) → nvme_flush() ← BARRIER 3
//
// Inverting this order = guaranteed corruption on next reboot.
//
// RULE DEAD-01  : EPOCH_COMMIT_LOCK is never acquired by GC.
// RULE EPOCH-03 : EPOCH_COMMIT_LOCK — only one commit at a time.
// RULE EPOCH-05 : early commit if EpochRoot > 500 objects.
// RULE DAG-01   : epoch/ must NOT import storage/ directly.
//                 Dependencies on the superblock are injected via callbacks.
// RULE ARITH-02 : checked_add/saturating_* for all arithmetic.
// RULE OOM-02   : try_reserve before push.

use core::fmt;

use crate::fs::exofs::core::flags::EpochFlags;
use crate::fs::exofs::core::{DiskOffset, EpochId, ExofsError, ExofsResult, ObjectId};
use crate::fs::exofs::epoch::epoch_barriers::{
    nvme_barrier_after_data, nvme_barrier_after_record, nvme_barrier_after_root,
};
use crate::fs::exofs::epoch::epoch_commit_lock::{CommitActiveGuard, EPOCH_COMMIT_LOCK};
use crate::fs::exofs::epoch::epoch_record::EpochRecord;
use crate::fs::exofs::epoch::epoch_root::EpochRootInMemory;
use crate::fs::exofs::epoch::epoch_stats::EPOCH_STATS;

// =============================================================================
// CommitCallbacks — dependency injection (no storage/ import)
// =============================================================================

/// Callbacks injected by the storage layer for the commit.
///
/// RULE DAG-01: epoch/ does NOT import storage/. Dependencies are
/// passed via `const fn`-compatible function pointers.
pub struct CommitCallbacks<'a> {
    /// Reads the current EpochId from the superblock.
    pub get_current_epoch: &'a dyn Fn() -> EpochId,
    /// Advances the superblock EpochId after a successful commit.
    pub advance_epoch: &'a dyn Fn(EpochId) -> ExofsResult<()>,
    /// TSC timestamp.
    pub get_tsc: &'a dyn Fn() -> u64,
    /// Writes `data` at disk `offset`; returns bytes_written.
    pub write_fn: &'a dyn Fn(&[u8], DiskOffset) -> ExofsResult<usize>,
}

// =============================================================================
// CommitResult — result of a successful Epoch commit
// =============================================================================

/// Result of a successful Epoch commit.
#[derive(Debug)]
pub struct CommitResult {
    /// Identifier of the newly committed epoch.
    pub epoch_id: EpochId,
    /// Disk offset of the written slot.
    pub slot_offset: DiskOffset,
    /// Number of committed objects (total modified + deleted).
    pub object_count: u32,
    /// Commit duration in TSC cycles.
    pub duration_cycles: u64,
}

impl fmt::Display for CommitResult {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "CommitResult{{ epoch={} slot={} objects={} cycles={} }}",
            self.epoch_id.0, self.slot_offset.0, self.object_count, self.duration_cycles,
        )
    }
}

// =============================================================================
// CommitInput — parameters for a commit
// =============================================================================

/// Input parameters for the Epoch commit protocol.
pub struct CommitInput<'a> {
    /// EpochRoot containing the modifications.
    pub root: &'a EpochRootInMemory,
    /// Callbacks to the storage layer (RULE DAG-01).
    pub callbacks: CommitCallbacks<'a>,
    /// Disk offset where the serialized EpochRoot was written (after Phase 2).
    pub root_disk_offset: DiskOffset,
    /// Disk offset of the target slot for the EpochRecord (A, B, or C).
    pub slot_offset: DiskOffset,
    /// Disk offset of the previously validated slot (0 if none).
    pub prev_slot_offset: DiskOffset,
    /// Additional flags to merge into the EpochRecord.
    pub extra_flags: EpochFlags,
}

// =============================================================================
// Commit protocol — 3 phases + 3 barriers
// =============================================================================

/// Executes the full Epoch commit protocol with all 3 NVMe barriers.
///
/// # Safety invariant
/// This function is the ONLY one allowed to advance the superblock EpochId.
/// It is protected by EPOCH_COMMIT_LOCK (rule EPOCH-03).
///
/// # Operation order (INVIOLABLE — rule EPOCH-01)
/// 1. Payload write (already done by caller) + BARRIER 1.
/// 2. EpochRoot write (already done by caller) + BARRIER 2.
/// 3. EpochRecord write into slot + BARRIER 3.
///
/// # Returns
/// - `Ok(CommitResult)`: epoch committed, superblock updated.
/// - `Err(ExofsError::CommitInProgress)`: lock already held.
/// - Other errors: I/O failure, overflow, OOM, etc.
fn record_commit_abort() {
    let mut lock = EPOCH_COMMIT_LOCK.lock();
    lock.aborted_commits = lock.aborted_commits.saturating_add(1);
    EPOCH_STATS.inc_commits_aborted();
}

pub fn commit_epoch(input: CommitInput<'_>) -> ExofsResult<CommitResult> {
    let t_start = (input.callbacks.get_tsc)();

    // Serialize concurrent commits atomically without holding a `SpinLock`
    // (`PreemptGuard`) across blocking NVMe flushes and superblock I/O.
    let _active_commit = CommitActiveGuard::try_begin()?;
    {
        let mut lock = EPOCH_COMMIT_LOCK.lock();
        lock.commit_seq = lock.commit_seq.wrapping_add(1);
    }

    // Compute the next EpochId.
    let current_epoch = (input.callbacks.get_current_epoch)();
    let next_epoch = current_epoch.next().ok_or_else(|| {
        record_commit_abort();
        ExofsError::OffsetOverflow
    })?;

    // ── Phase 1: BARRIER after payload ─────────────────────────────────────
    // The payload was written by the caller BEFORE this call.
    // RULE EPOCH-01 Phase 1: nvme_flush() ← MANDATORY.
    if let Err(e) = nvme_barrier_after_data() {
        record_commit_abort();
        EPOCH_STATS.inc_barrier_failures();
        return Err(e);
    }
    EPOCH_STATS.inc_barriers_data();
    crate::scheduler::core::switch::maybe_yield_kthread();

    // ── Phase 2: BARRIER after EpochRoot ───────────────────────────────────
    // The EpochRoot was serialized and written BEFORE this call.
    // RULE EPOCH-01 Phase 2: nvme_flush() ← MANDATORY.
    if let Err(e) = nvme_barrier_after_root() {
        record_commit_abort();
        EPOCH_STATS.inc_barrier_failures();
        return Err(e);
    }
    EPOCH_STATS.inc_barriers_root();
    crate::scheduler::core::switch::maybe_yield_kthread();

    // ── Phase 3: Write EpochRecord into slot ───────────────────────────────
    let object_count = input.root.total_entries() as u32;
    let mut flags = input.root.flags;
    flags.set(EpochFlags::COMMITTED);
    flags.merge(input.extra_flags);

    // Select a representative ObjectId (first modified object, otherwise zero).
    let root_oid = input
        .root
        .modified_objects
        .first()
        .map(|e| ObjectId(e.object_id))
        .unwrap_or(ObjectId([0u8; 32]));

    // Create EpochRecord (104 bytes, without object_count).
    let tsc_now = (input.callbacks.get_tsc)();
    let record = EpochRecord::new(
        next_epoch,
        flags,
        tsc_now,
        root_oid,
        input.root_disk_offset,
        input.prev_slot_offset,
    );

    // Serialize EpochRecord into a 104-byte array.
    let record_bytes = record.to_bytes();

    // Physical write into the slot.
    let bytes_written =
        (input.callbacks.write_fn)(&record_bytes, input.slot_offset).map_err(|e| {
            record_commit_abort();
            e
        })?;
    crate::scheduler::core::switch::maybe_yield_kthread();

    // Check bytes_written (RULE WRITE-01).
    if bytes_written != 104 {
        record_commit_abort();
        EPOCH_STATS.inc_partial_commits();
        return Err(ExofsError::PartialWrite);
    }

    // RULE EPOCH-01 Phase 3: MANDATORY final barrier.
    if let Err(e) = nvme_barrier_after_record() {
        // The record is written but the barrier failed: ambiguous state.
        // The commit is considered aborted.
        record_commit_abort();
        EPOCH_STATS.inc_barrier_failures();
        return Err(e);
    }
    EPOCH_STATS.inc_barriers_record();
    crate::scheduler::core::switch::maybe_yield_kthread();

    // ── Advance superblock ─────────────────────────────────────────────────
    // Injected via callback — RULE DAG-01.
    (input.callbacks.advance_epoch)(next_epoch).map_err(|e| {
        record_commit_abort();
        e
    })?;

    // ── Statistics ─────────────────────────────────────────────────────────
    let t_end = (input.callbacks.get_tsc)();
    let duration = t_end.saturating_sub(t_start);
    EPOCH_STATS.inc_commits_ok();
    EPOCH_STATS.add_objects_committed(object_count as u64);
    EPOCH_STATS.record_commit_cycles(duration);
    if input.root.flags.contains(EpochFlags::HAS_DELETIONS) {
        EPOCH_STATS.inc_roots_with_deletions();
    }
    {
        let mut lock = EPOCH_COMMIT_LOCK.lock();
        lock.total_commits = lock.total_commits.saturating_add(1);
    }

    Ok(CommitResult {
        epoch_id: next_epoch,
        slot_offset: input.slot_offset,
        object_count,
        duration_cycles: duration,
    })
}

// =============================================================================
// CommitPhase — current protocol phase (for diagnostics)
// =============================================================================

/// Commit protocol phase (for abort logs).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum CommitPhase {
    /// Not started yet.
    Idle = 0,
    /// Phase 1: payload write.
    Payload = 1,
    /// Barrier 1 in progress.
    Barrier1 = 2,
    /// Phase 2: EpochRoot write.
    EpochRoot = 3,
    /// Barrier 2 in progress.
    Barrier2 = 4,
    /// Phase 3: EpochRecord write.
    EpochRecord = 5,
    /// Barrier 3 in progress.
    Barrier3 = 6,
    /// Advancing the superblock.
    AdvanceSuperblock = 7,
    /// Commit completed successfully.
    Done = 8,
    /// Commit aborted.
    Aborted = 255,
}

impl fmt::Display for CommitPhase {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Idle => write!(f, "IDLE"),
            Self::Payload => write!(f, "PAYLOAD"),
            Self::Barrier1 => write!(f, "BARRIER_1"),
            Self::EpochRoot => write!(f, "EPOCH_ROOT"),
            Self::Barrier2 => write!(f, "BARRIER_2"),
            Self::EpochRecord => write!(f, "EPOCH_RECORD"),
            Self::Barrier3 => write!(f, "BARRIER_3"),
            Self::AdvanceSuperblock => write!(f, "ADVANCE_SB"),
            Self::Done => write!(f, "DONE"),
            Self::Aborted => write!(f, "ABORTED"),
        }
    }
}

// =============================================================================
// AbortReason — reason for a commit abort
// =============================================================================

/// Reason why a commit was aborted.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum AbortReason {
    /// NVMe Phase 1 barrier failed.
    Barrier1Failed,
    /// NVMe Phase 2 barrier failed.
    Barrier2Failed,
    /// NVMe Phase 3 barrier failed.
    Barrier3Failed,
    /// EpochId overflow.
    EpochIdOverflow,
    /// Partial write of the EpochRecord slot.
    PartialWrite,
    /// Superblock advance failed.
    SuperblockAdvanceFailed,
    /// Lock already held (concurrent commit).
    LockContention,
}

impl fmt::Display for AbortReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Barrier1Failed => write!(f, "barrier_1_failed"),
            Self::Barrier2Failed => write!(f, "barrier_2_failed"),
            Self::Barrier3Failed => write!(f, "barrier_3_failed"),
            Self::EpochIdOverflow => write!(f, "epoch_id_overflow"),
            Self::PartialWrite => write!(f, "partial_write"),
            Self::SuperblockAdvanceFailed => write!(f, "superblock_advance_failed"),
            Self::LockContention => write!(f, "lock_contention"),
        }
    }
}

// =============================================================================
// Force-commit helper — forced commit under capacity pressure
// =============================================================================

/// Checks whether a forced commit is required (rule EPOCH-05).
///
/// Returns `true` if the delta is full (>= EPOCH_MAX_OBJECTS) or if
/// the EpochRoot is full.
#[inline]
pub fn should_force_commit(root: &EpochRootInMemory) -> bool {
    root.is_full()
}

/// Builds the appropriate flags for a forced commit.
pub fn forced_commit_flags(base: EpochFlags) -> EpochFlags {
    let mut f = base;
    f.set(EpochFlags::FORCE_COMMITTED);
    f
}
