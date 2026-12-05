// kernel/src/fs/exofs/epoch/epoch_recovery.rs
//
// ═══════════════════════════════════════════════════════════════════════════════
// Active Epoch recovery at mount time
// Ring 0 · no_std · Exo-OS
// ═══════════════════════════════════════════════════════════════════════════════
//
// Algorithm:
//   1. Read the 3 slots (A, B, C) and validate magic + checksum (CHAIN-01).
//   2. Select the slot with max(epoch_id) among valid ones.
//   3. Verify the integrity of the EpochRoot pointed to by this record (CHAIN-01).
//   4. Rebuild the EpochSlotSelector for future commits.
//   5. Optionally replay the redo log if RECOVERING flag is present.
//   6. Return the active EpochId + diagnostics.
//
// If only 1/3 slots valid → degraded mode (RULE EPOCH-04).
// If 0/3 slots valid → Err(ExofsError::NoValidEpoch) = fresh volume.
//
// RULE CHAIN-01 : magic + checksum per page BEFORE reading entries.
// RULE DAG-01   : no storage/ import — callbacks injected.
// RULE ARITH-02 : checked_add / saturating_* for all arithmetic.
// RULE OOM-02   : try_reserve before push.

use alloc::vec::Vec;
use core::fmt;

use crate::fs::exofs::core::{DiskOffset, EpochId, ExofsError, ExofsResult};
use crate::fs::exofs::epoch::epoch_record::EpochRecord;
use crate::fs::exofs::epoch::epoch_root::verify_epoch_root_page;
use crate::fs::exofs::epoch::epoch_slots::{parse_slot_data, EpochSlot, EpochSlotSelector};
use crate::fs::exofs::epoch::epoch_stats::EPOCH_STATS;

// =============================================================================
// Recovery phase
// =============================================================================

/// Current phase in the epoch recovery procedure.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum RecoveryPhase {
    /// Initialization — no phase started.
    Idle,
    /// Reading slots A/B/C.
    ReadingSlots,
    /// Selecting the active slot among valid ones.
    SelectingActiveSlot,
    /// Verifying the EpochRoot pointed to by the active record.
    VerifyingEpochRoot,
    /// Replaying the redo log (RECOVERING flag present).
    ReplayingRedoLog,
    /// Updating the in-memory superblock.
    UpdatingSuperblock,
    /// Recovery completed successfully.
    Complete,
    /// Recovery failed.
    Failed,
}

impl fmt::Display for RecoveryPhase {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RecoveryPhase::Idle => write!(f, "Idle"),
            RecoveryPhase::ReadingSlots => write!(f, "ReadingSlots"),
            RecoveryPhase::SelectingActiveSlot => write!(f, "SelectingActiveSlot"),
            RecoveryPhase::VerifyingEpochRoot => write!(f, "VerifyingEpochRoot"),
            RecoveryPhase::ReplayingRedoLog => write!(f, "ReplayingRedoLog"),
            RecoveryPhase::UpdatingSuperblock => write!(f, "UpdatingSuperblock"),
            RecoveryPhase::Complete => write!(f, "Complete"),
            RecoveryPhase::Failed => write!(f, "Failed"),
        }
    }
}

// =============================================================================
// Recovery result
// =============================================================================

/// Result of the active epoch recovery procedure.
#[derive(Debug)]
pub struct RecoveryResult {
    /// Recovered active epoch.
    pub active_epoch_id: EpochId,
    /// Slot containing the active EpochRecord.
    pub active_slot: EpochSlot,
    /// Number of healthy slots (0–3).
    pub valid_slot_count: u8,
    /// Ready-to-use selector for subsequent commits.
    pub slot_selector: EpochSlotSelector,
    /// True if the recovered epoch had the RECOVERING flag (prior crash).
    pub needs_redo: bool,
    /// Detailed recovery diagnostics.
    pub diagnostics: RecoveryDiagnostics,
}

// =============================================================================
// Recovery diagnostics
// =============================================================================

/// Verification result for an individual slot.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum SlotCheckResult {
    /// Valid slot with the epoch_id read.
    Valid(u64),
    /// Empty slot (fresh or blank volume).
    Empty,
    /// I/O error during read.
    IoError,
    /// Invalid checksum.
    ChecksumMismatch,
    /// Invalid magic.
    MagicMismatch,
    /// Slot not yet checked.
    NotChecked,
}

impl fmt::Display for SlotCheckResult {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SlotCheckResult::Valid(e) => write!(f, "Valid(epoch={})", e),
            SlotCheckResult::Empty => write!(f, "Empty"),
            SlotCheckResult::IoError => write!(f, "IoError"),
            SlotCheckResult::ChecksumMismatch => write!(f, "ChecksumMismatch"),
            SlotCheckResult::MagicMismatch => write!(f, "MagicMismatch"),
            SlotCheckResult::NotChecked => write!(f, "NotChecked"),
        }
    }
}

/// Complete diagnostics for the recovery procedure.
#[derive(Debug)]
pub struct RecoveryDiagnostics {
    /// Per-slot result: [A, B, C].
    pub slot_results: [SlotCheckResult; 3],
    /// True if the active record's EpochRoot is valid.
    pub epoch_root_valid: bool,
    /// Number of epochs replayed from the redo log (0 if no crash).
    pub redo_epochs_replayed: u32,
    /// True if mounted in degraded mode (< 3 valid slots).
    pub degraded_mode: bool,
    /// Final phase reached.
    pub final_phase: RecoveryPhase,
    /// Total recovery duration in TSC cycles.
    pub duration_cycles: u64,
}

impl RecoveryDiagnostics {
    /// Creates blank diagnostics.
    fn new() -> Self {
        Self {
            slot_results: [SlotCheckResult::NotChecked; 3],
            epoch_root_valid: false,
            redo_epochs_replayed: 0,
            degraded_mode: false,
            final_phase: RecoveryPhase::Idle,
            duration_cycles: 0,
        }
    }
}

impl fmt::Display for RecoveryDiagnostics {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "RecoveryDiagnostics {{ A={}, B={}, C={}, root_valid={}, \
             redo_replayed={}, degraded={}, phase={}, cycles={} }}",
            self.slot_results[0],
            self.slot_results[1],
            self.slot_results[2],
            self.epoch_root_valid,
            self.redo_epochs_replayed,
            self.degraded_mode,
            self.final_phase,
            self.duration_cycles,
        )
    }
}

// =============================================================================
// Injected callbacks (DAG-01: no storage/ import)
// =============================================================================

/// Read function for a 104-byte block at the given offset.
/// Signature: (offset, buf) → Ok(()) or Err.
pub type ReadFn<'a> = &'a dyn Fn(DiskOffset, &mut [u8; 104]) -> ExofsResult<()>;

/// Read function for a complete EpochRoot page.
/// Signature: (offset, buf, max_len) → Ok(()) or Err.
pub type ReadPageFn<'a> = &'a dyn Fn(DiskOffset, &mut Vec<u8>, usize) -> ExofsResult<()>;

/// Callback to update the current EpochId (injected by storage layer).
/// Signature: (new_epoch_id) → Ok(()) or Err.
pub type SetEpochFn<'a> = &'a dyn Fn(EpochId) -> ExofsResult<()>;

/// Injected TSC clock.
pub type TscFn<'a> = &'a dyn Fn() -> u64;

// =============================================================================
// Recovery parameters
// =============================================================================

/// Bundled parameters for the recovery procedure.
pub struct RecoveryParams<'a> {
    /// Total volume size in bytes (for computing slot C offset).
    pub disk_size: DiskOffset,
    /// 104-byte read function.
    pub read_fn: ReadFn<'a>,
    /// Page read function (EpochRoot).
    pub read_page: ReadPageFn<'a>,
    /// Callback to update the current epoch in the superblock.
    pub set_epoch_fn: SetEpochFn<'a>,
    /// TSC timestamp (for duration measurement).
    pub tsc_fn: TscFn<'a>,
    /// Size of an EpochRoot page (typically 4096).
    pub page_size: usize,
}

// =============================================================================
// Main recovery procedure
// =============================================================================

/// Recovers the active Epoch by reading and validating all 3 slots.
///
/// # Parameters
/// - `params` : all bundled parameters (injected callbacks, DAG-01).
///
/// # Returns
/// - `Ok(RecoveryResult)` on success.
/// - `Err(ExofsError::NoValidEpoch)` if no valid epoch exists (fresh volume).
/// - Other errors: critical I/O failure.
///
/// # Invariants
/// - Magic ALWAYS verified before checksum (CHAIN-01).
/// - No acquisition of EPOCH_COMMIT_LOCK here (DEAD-01).
/// - No unbounded allocation — every Vec is pre-reserved (OOM-02).
pub fn recover_active_epoch(params: RecoveryParams<'_>) -> ExofsResult<RecoveryResult> {
    let start_tsc = (params.tsc_fn)();
    let mut diag = RecoveryDiagnostics::new();
    diag.final_phase = RecoveryPhase::ReadingSlots;

    let disk_size = params.disk_size;
    let page_size = if params.page_size == 0 {
        4096
    } else {
        params.page_size
    };

    let mut selector = EpochSlotSelector::new(disk_size);
    let mut records: [Option<EpochRecord>; 3] = [None, None, None];

    // ── Step 1: read and validate all 3 slots ──────────────────────────────
    let slots = [EpochSlot::A, EpochSlot::B, EpochSlot::C];
    for &slot in &slots {
        let idx = slot as usize;
        let offset = match slot.disk_offset(disk_size) {
            Ok(o) => o,
            Err(_) => {
                diag.slot_results[idx] = SlotCheckResult::IoError;
                selector.update_slot(slot, false, 0);
                continue;
            }
        };

        let mut buf = [0u8; 104];
        match (params.read_fn)(offset, &mut buf) {
            Ok(()) => {}
            Err(_) => {
                diag.slot_results[idx] = SlotCheckResult::IoError;
                selector.update_slot(slot, false, 0);
                EPOCH_STATS.inc_recovery_slot_io_errors();
                continue;
            }
        }

        match parse_slot_data(&buf) {
            Ok(Some(record)) => {
                let eid = record.epoch_id;
                selector.update_slot(slot, true, eid);
                diag.slot_results[idx] = SlotCheckResult::Valid(eid);
                records[idx] = Some(record);
            }
            Ok(None) => {
                // Empty slot (new volume, or slot never written yet).
                diag.slot_results[idx] = SlotCheckResult::Empty;
                selector.update_slot(slot, false, 0);
            }
            Err(ExofsError::ChecksumMismatch) => {
                // RULE CHAIN-01: invalid checksum = corrupted slot.
                diag.slot_results[idx] = SlotCheckResult::ChecksumMismatch;
                selector.update_slot(slot, false, 0);
                EPOCH_STATS.inc_recovery_checksum_errors();
            }
            Err(ExofsError::MagicMismatch) => {
                diag.slot_results[idx] = SlotCheckResult::MagicMismatch;
                selector.update_slot(slot, false, 0);
                EPOCH_STATS.inc_recovery_slot_magic_errors();
            }
            Err(e) => return Err(e),
        }
    }

    // ── Step 2: select active slot ─────────────────────────────────────────
    diag.final_phase = RecoveryPhase::SelectingActiveSlot;

    let valid_count = selector.valid_count();
    if valid_count == 0 {
        return Err(ExofsError::NoValidEpoch);
    }

    let (active_slot, active_epoch_raw) = selector
        .find_latest_valid_slot()
        .ok_or(ExofsError::NoValidEpoch)?;

    let active_record = records[active_slot as usize]
        .as_ref()
        .ok_or(ExofsError::CorruptedStructure)?;

    // ── Step 3: verify pointed EpochRoot (CHAIN-01) ────────────────────────
    diag.final_phase = RecoveryPhase::VerifyingEpochRoot;
    let root_offset = DiskOffset(active_record.root_offset);

    if root_offset.0 != 0 {
        // Allocate a buffer page — pre-reserved (OOM-02).
        let mut page_buf: Vec<u8> = Vec::new();
        page_buf
            .try_reserve(page_size)
            .map_err(|_| ExofsError::NoMemory)?;
        page_buf.resize(page_size, 0u8);

        (params.read_page)(root_offset, &mut page_buf, page_size)?;

        // RULE CHAIN-01: magic BEFORE checksum.
        verify_epoch_root_page(&page_buf)?;
        diag.epoch_root_valid = true;
    } else {
        // Zero offset = empty epoch (first commit never created).
        diag.epoch_root_valid = true;
    }

    // ── Step 4: replay redo log if prior crash ─────────────────────────────
    let needs_redo = active_record.is_recovering();
    if needs_redo {
        diag.final_phase = RecoveryPhase::ReplayingRedoLog;
        let replayed = redo_log_replay(active_record, params.read_page, page_size)?;
        diag.redo_epochs_replayed = replayed;
        EPOCH_STATS.inc_recovery_epochs_replayed();
    }

    // ── Step 5: update in-memory superblock ────────────────────────────────
    diag.final_phase = RecoveryPhase::UpdatingSuperblock;

    let active_epoch_id = EpochId(active_epoch_raw);
    (params.set_epoch_fn)(active_epoch_id)?;

    // ── Statistics ─────────────────────────────────────────────────────────
    if valid_count < 3 {
        diag.degraded_mode = true;
        EPOCH_STATS.inc_recovery_degraded_mounts();
    }

    let end_tsc = (params.tsc_fn)();
    diag.duration_cycles = end_tsc.saturating_sub(start_tsc);
    diag.final_phase = RecoveryPhase::Complete;

    Ok(RecoveryResult {
        active_epoch_id,
        active_slot,
        valid_slot_count: valid_count,
        slot_selector: selector,
        needs_redo,
        diagnostics: diag,
    })
}

// =============================================================================
// Redo log replay
// =============================================================================

/// Replays uncommitted epochs from the active EpochRecord's redo log.
///
/// Returns the number of root pages actually traversed.
///
/// # Design notes
/// - If the EpochRecord has the RECOVERING flag, a commit was in progress
///   at crash time. We verify and count the valid pages.
/// - This function is conservative: it does not modify any on-disk state.
/// - RECUR-01: no recursion, iterative loop only.
fn redo_log_replay(
    record: &EpochRecord,
    read_page: ReadPageFn<'_>,
    page_size: usize,
) -> ExofsResult<u32> {
    let root_offset = DiskOffset(record.root_offset);
    if root_offset.0 == 0 {
        return Ok(0);
    }

    let mut current_offset = root_offset;
    let mut pages_replayed: u32 = 0;
    // Safety bound to prevent infinite loops on a corrupted chain.
    let max_pages: u32 = 65536;

    loop {
        if pages_replayed >= max_pages {
            break;
        }

        let mut page_buf: Vec<u8> = Vec::new();
        page_buf
            .try_reserve(page_size)
            .map_err(|_| ExofsError::NoMemory)?;
        page_buf.resize(page_size, 0u8);

        match read_page(current_offset, &mut page_buf, page_size) {
            Ok(()) => {}
            Err(_) => break,
        }

        // CHAIN-01: magic before checksum.
        match verify_epoch_root_page(&page_buf) {
            Ok(()) => {}
            Err(_) => break,
        }

        pages_replayed = pages_replayed.saturating_add(1);

        // Read next_page pointer from the header.
        // EpochRootPageHeader format: magic(4)+checksum(32)+epoch_id(8)+next_page(8)+...
        // next_page field offset = 4 + 32 + 8 = 44.
        if page_buf.len() < 52 {
            break;
        }
        let next_offset_bytes: [u8; 8] = {
            let mut arr = [0u8; 8];
            arr.copy_from_slice(&page_buf[44..52]);
            arr
        };
        let next_offset = u64::from_le_bytes(next_offset_bytes);

        const CHAIN_PLACEHOLDER: u64 = 0xDEAD_BEEF_DEAD_BEEF;
        if next_offset == 0 || next_offset == CHAIN_PLACEHOLDER {
            break;
        }

        current_offset = DiskOffset(next_offset);
    }

    Ok(pages_replayed)
}

// =============================================================================
// Diagnostic helpers
// =============================================================================

/// Returns `true` if fewer than 3 slots are valid.
#[inline]
pub fn is_degraded_recovery(results: &[SlotCheckResult; 3]) -> bool {
    let valid = results
        .iter()
        .filter(|r| matches!(r, SlotCheckResult::Valid(_)))
        .count();
    valid < 3
}

/// Extracts the maximum EpochId among valid slots.
///
/// Returns `None` if no slot is valid.
pub fn max_valid_epoch(results: &[SlotCheckResult; 3]) -> Option<u64> {
    results
        .iter()
        .filter_map(|r| {
            if let SlotCheckResult::Valid(e) = r {
                Some(*e)
            } else {
                None
            }
        })
        .max()
}

// =============================================================================
// Recovery statistics
// =============================================================================

/// Immutable snapshot of recovery statistics.
#[derive(Debug, Copy, Clone)]
pub struct RecoveryStats {
    /// Number of degraded mounts (< 3 valid slots).
    pub degraded_mounts: u64,
    /// Number of epochs replayed after a crash.
    pub epochs_replayed: u64,
    /// I/O errors on slots.
    pub slot_io_errors: u64,
    /// Checksum errors on slots.
    pub checksum_errors: u64,
    /// Magic errors on slots.
    pub slot_magic_errors: u64,
}

impl fmt::Display for RecoveryStats {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "RecoveryStats {{ degraded={}, replayed={}, io_err={}, \
             checksum_err={}, magic_err={} }}",
            self.degraded_mounts,
            self.epochs_replayed,
            self.slot_io_errors,
            self.checksum_errors,
            self.slot_magic_errors,
        )
    }
}

/// Collects a snapshot of recovery statistics from EPOCH_STATS.
pub fn snapshot_recovery_stats() -> RecoveryStats {
    let snap = EPOCH_STATS.snapshot();
    RecoveryStats {
        degraded_mounts: snap.recovery.degraded_mounts,
        epochs_replayed: snap.recovery.epochs_replayed,
        slot_io_errors: snap.recovery.slot_io_errors,
        checksum_errors: snap.recovery.checksum_errors,
        slot_magic_errors: snap.recovery.slot_magic_errors,
    }
}

// =============================================================================
// Post-recovery validation
// =============================================================================

/// Validates the consistency of a RecoveryResult.
///
/// Checks:
/// - valid_slot_count ∈ [1, 3].
/// - active_epoch_id != EpochId(0).
/// - diagnostics.final_phase == Complete.
pub fn validate_recovery_result(result: &RecoveryResult) -> ExofsResult<()> {
    if result.valid_slot_count == 0 || result.valid_slot_count > 3 {
        return Err(ExofsError::CorruptedStructure);
    }
    if result.active_epoch_id.0 == 0 {
        return Err(ExofsError::CorruptedStructure);
    }
    if result.diagnostics.final_phase != RecoveryPhase::Complete {
        return Err(ExofsError::CorruptedStructure);
    }
    Ok(())
}

/// Compact summary of a recovery for kernel log display.
#[derive(Debug, Copy, Clone)]
pub struct RecoverySummary {
    pub active_epoch_id: EpochId,
    pub active_slot: EpochSlot,
    pub valid_slot_count: u8,
    pub degraded: bool,
    pub redo_replayed: u32,
}

impl fmt::Display for RecoverySummary {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "Recovery OK: epoch={} slot={:?} valid={}/3{} redo={}",
            self.active_epoch_id.0,
            self.active_slot,
            self.valid_slot_count,
            if self.degraded { " [DEGRADED]" } else { "" },
            self.redo_replayed,
        )
    }
}

/// Builds a RecoverySummary from a RecoveryResult.
pub fn recovery_summary(result: &RecoveryResult) -> RecoverySummary {
    RecoverySummary {
        active_epoch_id: result.active_epoch_id,
        active_slot: result.active_slot,
        valid_slot_count: result.valid_slot_count,
        degraded: result.diagnostics.degraded_mode,
        redo_replayed: result.diagnostics.redo_epochs_replayed,
    }
}
