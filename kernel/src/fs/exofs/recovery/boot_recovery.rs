//! boot_recovery.rs — ExoFS boot recovery sequence (no_std).
//!
//! Orchestrates full recovery during filesystem mount:
//! best A/B/C slot selection, incomplete epoch replay, conditional fsck.
//!
//! # Applied spec rules
//! - **HDR-03**: magic verified FIRST on all headers (delegated to submodules).
//! - **HASH-02**: `verify_blob_id` on replayed data (delegated to `epoch_replay`).
//! - **OOM-02**: `try_reserve(1)` before every `Vec::push`.
//! - **ARITH-02**: `checked_add` for counters.
//! - **WRITE-02**: write verification in submodules.

extern crate alloc;
use super::checkpoint::{RecoveryPhase, CHECKPOINT_STORE};
use super::fsck::FsckOptions;
use super::recovery_audit::RECOVERY_AUDIT;
use super::recovery_log::RECOVERY_LOG;
use crate::fs::exofs::core::{EpochId, ExofsError, ExofsResult};
use crate::fs::exofs::storage::virtio_adapter;
use crate::fs::exofs::syscall::{epoch_commit, object_store};
use core::sync::atomic::{AtomicBool, Ordering};

// ── Block device trait ───────────────────────────────────────────────────────

/// Block device abstraction for recovery operations.
///
/// Implemented by the storage subsystem to pass the device handle
/// to recovery modules (slot_recovery, epoch_replay, fsck, …).
pub trait BlockDevice: Send + Sync {
    /// Reads a block of size `device.block_size()` from the given LBA.
    fn read_block(&self, lba: u64, buf: &mut [u8]) -> ExofsResult<()>;

    /// Writes a block of size `device.block_size()` to the given LBA.
    ///
    /// # WRITE-02
    /// Implementations must guarantee that `buf.len() == block_size()`.
    fn write_block(&self, lba: u64, buf: &[u8]) -> ExofsResult<()>;

    /// Returns the size of a block in bytes (e.g., 512, 4096).
    fn block_size(&self) -> u32;

    /// Returns the total device size in blocks.
    fn total_blocks(&self) -> u64;

    /// NVMe flush / memory barrier (FLUSH+FUA equivalent).
    ///
    /// Must be called between the data → root → record phases (RULE 7).
    fn flush(&self) -> ExofsResult<()>;
}

// ── Recovery options ─────────────────────────────────────────────────────────

/// Options configuring the boot recovery sequence.
#[derive(Clone, Copy, Debug)]
pub struct BootRecoveryOptions {
    /// Force fsck even if the dirty flag is absent.
    pub force_fsck: bool,
    /// Dry-run mode: no writes to disk.
    pub dry_run: bool,
    /// Maximum number of errors before aborting fsck.
    pub max_fsck_errors: u32,
    /// Enable epoch replay even if `dirty_flag` is false.
    pub force_replay: bool,
    /// Recovery timeout in milliseconds (0 = no timeout).
    pub timeout_ms: u64,
}

impl Default for BootRecoveryOptions {
    fn default() -> Self {
        Self {
            force_fsck: false,
            dry_run: false,
            max_fsck_errors: 256,
            force_replay: false,
            timeout_ms: 0,
        }
    }
}

// ── Recovery result ──────────────────────────────────────────────────────────

/// Result of the complete boot recovery sequence.
#[derive(Clone, Debug)]
pub struct BootRecoveryResult {
    /// Selected slot (0=A, 1=B, 2=C).
    pub selected_slot: u8,
    /// EpochId recovered from the selected slot.
    pub recovered_epoch: EpochId,
    /// `true` if an epoch replay was performed.
    pub replayed: bool,
    /// Number of blocks replayed.
    pub n_replayed: u32,
    /// `true` if fsck was required.
    pub fsck_needed: bool,
    /// `true` if fsck was actually executed.
    pub fsck_done: bool,
    /// Total number of errors detected.
    pub total_errors: u32,
    /// Total number of repairs applied.
    pub total_repairs: u32,
    /// Completed fsck phases (bitmask: bit N = phase N+1 completed).
    pub phases_completed: u8,
    /// ID of the final saved checkpoint.
    pub final_checkpoint_id: u64,
}

impl BootRecoveryResult {
    /// `true` if recovery completed without errors.
    #[inline]
    pub fn is_clean(&self) -> bool {
        self.total_errors == 0
    }

    /// `true` if repairs were necessary.
    #[inline]
    pub fn had_repairs(&self) -> bool {
        self.total_repairs > 0
    }
}

// ── Internal steps ───────────────────────────────────────────────────────────

/// Internal progress of the boot recovery sequence (for progressive checkpoints).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)]
enum BootStep {
    Init,
    SlotSelected,
    EpochVerified,
    ReplayDone,
    FsckDone,
    Complete,
}

// ── Recovery in progress (atomic guard) ──────────────────────────────────────

/// `true` if a boot recovery sequence is in progress.
static RECOVERY_IN_PROGRESS: AtomicBool = AtomicBool::new(false);

// ── Main implementation ──────────────────────────────────────────────────────

/// Executor for the boot recovery sequence.
pub struct BootRecovery;

impl BootRecovery {
    /// Executes the complete boot recovery sequence.
    ///
    /// # Sequence
    /// 1. Log `BootStart` + audit `RecoveryStarted`.
    /// 2. Read and validate the 3 slots (HDR-03 in `slot_recovery`).
    /// 3. Select the slot with valid `max(epoch_id)`.
    /// 4. If `dirty_flag` || `force_replay` → epoch replay (HASH-02 in `epoch_replay`).
    /// 5. Save an intermediate checkpoint.
    /// 6. If `dirty_flag` || `force_fsck` → trigger fsck (phases 1→4).
    /// 7. Save a final checkpoint.
    /// 8. Log `BootDone` + audit `RecoveryCompleted`.
    ///
    /// # Errors
    /// - `ExofsError::InvalidState`: a recovery is already in progress.
    /// - Any error propagated from `slot_recovery`, `epoch_replay`, or `fsck`.
    pub fn run(
        device: &mut dyn BlockDevice,
        options: &BootRecoveryOptions,
    ) -> ExofsResult<BootRecoveryResult> {
        // Guard: only one recovery at a time.
        if RECOVERY_IN_PROGRESS.swap(true, Ordering::SeqCst) {
            return Err(ExofsError::CommitInProgress);
        }

        let result = Self::run_inner(device, options);

        RECOVERY_IN_PROGRESS.store(false, Ordering::SeqCst);
        result
    }

    fn run_inner(
        device: &mut dyn BlockDevice,
        options: &BootRecoveryOptions,
    ) -> ExofsResult<BootRecoveryResult> {
        // ── Initialization ──────────────────────────────────────────────────
        RECOVERY_LOG.log_boot_start();
        RECOVERY_AUDIT.record_recovery_started(EpochId(0));

        let mut total_errors: u32 = 0;
        let mut total_repairs: u32 = 0;
        let mut phases_completed: u8 = 0;

        // ── Step 1: slot selection ─────────────────────────────────────────
        let slot_result = super::slot_recovery::SlotRecovery::select_best(device).map_err(|e| {
            RECOVERY_LOG.log_error(0x01, 0);
            // Convert ExofsError to POSIX errno code (negative),
            // then pass the positive errno value (u32) to the audit for readability.
            RECOVERY_AUDIT.record_recovery_failed(
                EpochId(0),
                (-crate::syscall::errno::exofs_err_to_errno(e)) as u32,
            );
            e
        })?;

        RECOVERY_LOG.log_slot_selected(slot_result.selected_slot.0);
        RECOVERY_AUDIT.record_slot_selected(slot_result.selected_slot.0, slot_result.epoch_id.0);

        // Checkpoint after slot selection.
        let _cp1 = CHECKPOINT_STORE.save(
            RecoveryPhase::SlotRead,
            slot_result.epoch_id,
            total_errors,
            total_repairs,
        );

        // ── Step 2: epoch verification ─────────────────────────────────────
        let epoch_id = slot_result.epoch_id;

        let _cp2 = CHECKPOINT_STORE.save(
            RecoveryPhase::EpochFound,
            epoch_id,
            total_errors,
            total_repairs,
        );

        // ── Step 3: replay if needed ───────────────────────────────────────
        let needs_replay = slot_result.needs_replay || options.force_replay;
        let mut n_replayed = 0u32;
        let mut replayed = false;

        if needs_replay {
            RECOVERY_LOG.log_replay_start(epoch_id.0);

            let replay_result = super::epoch_replay::EpochReplay::replay(device, epoch_id)
                .map_err(|e| {
                    RECOVERY_LOG.log_error(0x02, epoch_id.0);
                    e
                })?;

            n_replayed = replay_result.n_replayed;
            replayed = true;

            RECOVERY_LOG.log_replay_done(n_replayed);
            RECOVERY_AUDIT.record_epoch_replayed(epoch_id, n_replayed);

            if replay_result.n_skipped > 0 {
                // ARITH-02: checked_add for the error counter.
                total_errors = total_errors
                    .checked_add(replay_result.n_skipped)
                    .unwrap_or(u32::MAX);
            }

            let _cp3 = CHECKPOINT_STORE.save(
                RecoveryPhase::Replayed,
                epoch_id,
                total_errors,
                total_repairs,
            );
        }

        // ── Step 4: conditional fsck ───────────────────────────────────────
        let fsck_needed = slot_result.dirty_flag || options.force_fsck;
        let mut fsck_done = false;

        if fsck_needed {
            RECOVERY_LOG.log_fsck_started();
            RECOVERY_AUDIT.record_phase_started(0); // Global phase.

            let fsck_opts = super::fsck::FsckOptions {
                run_phase1: true,
                run_phase2: true,
                run_phase3: true,
                run_phase4: true,
                auto_repair: !options.dry_run,
                max_total_errors: options.max_fsck_errors,
                ..FsckOptions::default()
            };

            let fsck_result =
                super::fsck::Fsck::run_with_options(device, &fsck_opts).map_err(|e| {
                    RECOVERY_LOG.log_error(0x03, 0);
                    e
                })?;

            // ARITH-02: checked_add to accumulate counters.
            total_errors = total_errors
                .checked_add(fsck_result.total_errors)
                .unwrap_or(u32::MAX);
            total_repairs = total_repairs
                .checked_add(fsck_result.total_repairs)
                .unwrap_or(u32::MAX);

            phases_completed = fsck_result.phases_completed;
            fsck_done = true;

            RECOVERY_LOG.log_fsck_done(total_errors);
            RECOVERY_AUDIT.record_phase_done(0, total_errors);

            // Checkpoints after each phase.
            if fsck_result.phases_completed & 0x01 != 0 {
                let _ = CHECKPOINT_STORE.save(
                    RecoveryPhase::Phase1Done,
                    epoch_id,
                    total_errors,
                    total_repairs,
                );
            }
            if fsck_result.phases_completed & 0x02 != 0 {
                let _ = CHECKPOINT_STORE.save(
                    RecoveryPhase::Phase2Done,
                    epoch_id,
                    total_errors,
                    total_repairs,
                );
            }
            if fsck_result.phases_completed & 0x04 != 0 {
                let _ = CHECKPOINT_STORE.save(
                    RecoveryPhase::Phase3Done,
                    epoch_id,
                    total_errors,
                    total_repairs,
                );
            }
            if fsck_result.phases_completed & 0x08 != 0 {
                let _ = CHECKPOINT_STORE.save(
                    RecoveryPhase::Phase4Done,
                    epoch_id,
                    total_errors,
                    total_repairs,
                );
            }
        }

        // ── Step 5: final checkpoint ───────────────────────────────────────
        let final_cp_id = CHECKPOINT_STORE
            .save(
                RecoveryPhase::Complete,
                epoch_id,
                total_errors,
                total_repairs,
            )
            .map(|id| id.0)
            .unwrap_or(0);

        RECOVERY_LOG.log_checkpoint_saved(final_cp_id);
        RECOVERY_LOG.log_boot_done();
        RECOVERY_AUDIT.record_recovery_completed(epoch_id, total_repairs);

        Ok(BootRecoveryResult {
            selected_slot: slot_result.selected_slot.0,
            recovered_epoch: epoch_id,
            replayed,
            n_replayed,
            fsck_needed,
            fsck_done,
            total_errors,
            total_repairs,
            phases_completed,
            final_checkpoint_id: final_cp_id,
        })
    }

    /// Returns `true` if a recovery is currently in progress.
    #[inline]
    pub fn is_running() -> bool {
        RECOVERY_IN_PROGRESS.load(Ordering::SeqCst)
    }
}

// ── Simplified entry point (ExoFS init) ──────────────────────────────────────

struct SharedBlockDevice<'a> {
    inner: &'a dyn BlockDevice,
}

impl BlockDevice for SharedBlockDevice<'_> {
    fn read_block(&self, lba: u64, buf: &mut [u8]) -> ExofsResult<()> {
        self.inner.read_block(lba, buf)
    }

    fn write_block(&self, lba: u64, buf: &[u8]) -> ExofsResult<()> {
        self.inner.write_block(lba, buf)
    }

    fn block_size(&self) -> u32 {
        self.inner.block_size()
    }

    fn total_blocks(&self) -> u64 {
        self.inner.total_blocks()
    }

    fn flush(&self) -> ExofsResult<()> {
        self.inner.flush()
    }
}

fn minimal_recovery_log(epoch: EpochId) {
    RECOVERY_LOG.log_boot_start();
    RECOVERY_AUDIT.record_recovery_started(epoch);
    RECOVERY_LOG.log_boot_done();
    RECOVERY_AUDIT.record_recovery_completed(epoch, 0);
}

/// Entry point called by `exofs/mod.rs` during init.
///
/// If a global block device is available, executes full recovery
/// (slot selection, replay, conditional fsck). Without a disk or on a blank disk,
/// keeps the minimal path so as not to break the initial formatting.
pub fn boot_recovery_sequence(disk_size_bytes: u64) -> ExofsResult<()> {
    // DIAGNOSTIC-BOOT-FS (temporary): bypass recovery disk reads
    // to isolate the triple fault in the virtio block read. Remove once the
    // virtio cause is identified. FS then starts in blank mode (without recovery).
    if option_env!("EXO_SKIP_RECOVERY").is_some() {
        minimal_recovery_log(EpochId(0));
        return Ok(());
    }
    match virtio_adapter::with_global_disk(|device| {
        let device_size = device
            .total_blocks()
            .saturating_mul(device.block_size() as u64);
        if disk_size_bytes != 0 && disk_size_bytes > device_size {
            return Err(ExofsError::InvalidSize);
        }
        let mut shared = SharedBlockDevice { inner: device };
        let result = BootRecovery::run(&mut shared, &BootRecoveryOptions::default())?;
        epoch_commit::set_current_epoch(result.recovered_epoch.0);
        let _ = object_store::load_catalog_from_global_disk()?;
        Ok(())
    }) {
        Ok(()) => Ok(()),
        Err(ExofsError::Resource) => {
            minimal_recovery_log(EpochId(0));
            Ok(())
        }
        Err(ExofsError::InvalidMagic) | Err(ExofsError::BadMagic) => {
            minimal_recovery_log(EpochId(0));
            let _ = object_store::load_catalog_from_global_disk();
            Ok(())
        }
        Err(err) => Err(err),
    }
}

// ── Health report ────────────────────────────────────────────────────────────

/// Health report for the boot recovery subsystem.
#[derive(Clone, Copy, Debug)]
pub struct BootRecoveryHealth {
    /// `true` if no recovery is in progress.
    pub idle: bool,
    /// Number of checkpoints in memory.
    pub checkpoint_count: usize,
    /// Furthest phase seen.
    pub furthest_phase: RecoveryPhase,
    /// Errors in the recovery log.
    pub log_error_count: usize,
    /// Integrity violations in the audit.
    pub audit_violation_count: usize,
}

impl BootRecovery {
    /// Builds a subsystem health report.
    pub fn health() -> BootRecoveryHealth {
        let cp_diag = CHECKPOINT_STORE.diagnostic();
        let log_diag = RECOVERY_LOG.diagnostic();
        let aud_diag = RECOVERY_AUDIT.diagnostic();
        BootRecoveryHealth {
            idle: !Self::is_running(),
            checkpoint_count: cp_diag.count,
            furthest_phase: cp_diag.latest_phase,
            log_error_count: log_diag.error_count,
            audit_violation_count: aud_diag.violations,
        }
    }
}

// ── Unit tests ───────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_options_default() {
        let opts = BootRecoveryOptions::default();
        assert!(!opts.force_fsck);
        assert!(!opts.dry_run);
        assert_eq!(opts.max_fsck_errors, 256);
    }

    #[test]
    fn test_boot_recovery_result_clean() {
        let r = BootRecoveryResult {
            selected_slot: 0,
            recovered_epoch: EpochId(1),
            replayed: false,
            n_replayed: 0,
            fsck_needed: false,
            fsck_done: false,
            total_errors: 0,
            total_repairs: 0,
            phases_completed: 0,
            final_checkpoint_id: 1,
        };
        assert!(r.is_clean());
        assert!(!r.had_repairs());
    }

    #[test]
    fn test_guard_not_running() {
        assert!(!BootRecovery::is_running());
    }

    #[test]
    fn test_boot_recovery_sequence() {
        let r = boot_recovery_sequence(1024 * 1024);
        assert!(r.is_ok());
    }
}
