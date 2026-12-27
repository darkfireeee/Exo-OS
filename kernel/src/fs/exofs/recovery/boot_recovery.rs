//! boot_recovery.rs — ExoFS block device abstraction and boot sequence (no_std).
//!
//! Defines the `BlockDevice` trait used by storage drivers and the
//! `boot_recovery_sequence` entry point invoked during ExoFS initialization.

use crate::fs::exofs::core::{DiskOffset, ExofsError, ExofsResult};
use crate::fs::exofs::storage::{superblock, superblock_backup, virtio_adapter};
use crate::fs::exofs::syscall::epoch_commit::{self, SlotReadOutcome};
use crate::fs::exofs::syscall::{attributes, blob_names, object_store};

/// Upper bound of the legacy boot sweep for pre-fix volumes (catalog holds at
/// most ~8,191 entries at 2 blobs per epoch ≈ 4,095 epochs).
const LEGACY_EPOCH_SWEEP_MAX: u64 = 4_095;

/// Width of the constant-cost catch-up sweep just below the oldest protected
/// blob epoch, reclaiming evicted pairs not yet persisted before shutdown.
const CATCHUP_EPOCH_SWEEP_WINDOW: u64 = 8;

/// Best valid epoch slot discovered during boot recovery.
#[derive(Clone, Copy, Debug)]
struct SlotInfo {
    offset: DiskOffset,
    epoch_id: u64,
}

// ── Block device trait ───────────────────────────────────────────────────────

/// Block device abstraction for ExoFS block storage I/O.
///
/// Implemented by the storage subsystem to provide block-level access
/// to ExoFS storage and HAL drivers.
pub trait BlockDevice: Send + Sync {
    /// Reads a block of size `device.block_size()` from the given LBA.
    fn read_block(&self, lba: u64, buf: &mut [u8]) -> ExofsResult<()>;

    /// Writes a block of size `device.block_size()` to the given LBA.
    ///
    /// # WRITE-02
    /// Implementations must guarantee that `buf.len() == block_size()`.
    fn write_block(&self, lba: u64, buf: &[u8]) -> ExofsResult<()>;

    /// Reads several blocks that follow each other. A driver that can do it in one request should.
    fn read_blocks(&self, lba: u64, out: &mut [u8]) -> ExofsResult<()> {
        let mut blocks = out.chunks_exact_mut(self.block_size() as usize).enumerate();
        blocks.try_for_each(|(i, block)| self.read_block(lba + i as u64, block))
    }

    /// Writes several blocks that follow each other.
    fn write_blocks(&self, lba: u64, bytes: &[u8]) -> ExofsResult<()> {
        let mut blocks = bytes.chunks_exact(self.block_size() as usize).enumerate();
        blocks.try_for_each(|(i, block)| self.write_block(lba + i as u64, block))
    }

    /// Returns the size of a block in bytes (e.g., 512, 4096).
    fn block_size(&self) -> u32;

    /// Returns the total device size in blocks.
    fn total_blocks(&self) -> u64;

    /// NVMe flush / memory barrier (FLUSH+FUA equivalent).
    ///
    /// Must be called between the data → root → record phases (RULE 7).
    fn flush(&self) -> ExofsResult<()>;
}

// ── Simplified entry point (ExoFS init) ──────────────────────────────────────

/// Reads `epoch_current` from the best valid superblock mirror, or returns 0
/// if no valid superblock is present (virgin disk, tiny disk, or corrupted mirrors).
fn read_superblock_epoch(disk_size: u64) -> u64 {
    if disk_size < superblock::MIN_DISK_SIZE {
        return 0;
    }
    let read_fn = |offset: DiskOffset, buf: &mut [u8]| -> ExofsResult<usize> {
        let data = virtio_adapter::read_at_offset(offset, buf.len())?;
        if data.len() != buf.len() {
            return Err(ExofsError::IoError);
        }
        buf.copy_from_slice(&data);
        Ok(data.len())
    };
    let skip_mirror_end = object_store::is_sb_mirror_end_occupied();
    match superblock_backup::recover_superblock(disk_size, skip_mirror_end, &read_fn) {
        Ok(result) => {
            // The next save writes every copy again: this start is the only time somebody can learn of it.
            if result.corrupt_count != 0 {
                let text = alloc::format!("exofs: {} of the 3 copies of the superblock are damaged\n", result.corrupt_count);
                crate::arch::x86_64::terminal::debug_write(text.as_bytes());
            }
            result.superblock.epoch_current
        }
        // Virgin disk or corrupted/unreadable superblock mirrors: fall back to
        // the epoch slots alone (0 means no valid superblock epoch).
        Err(_) => 0,
    }
}

/// Reclaims stale epoch journal/root blobs in RAM at boot without persisting
/// the catalog (the next commit persists the cleaned catalog).
///
/// If any slot returned `SlotReadOutcome::IoError`, nothing is freed because
/// the unreadable slot may still reference an epoch root or journal.
fn cleanup_legacy_epoch_blobs(slots: &[SlotReadOutcome; 3]) {
    let (has_io_error, protected) = epoch_commit::protected_blob_epochs_from_slots(slots);
    if has_io_error {
        return;
    }
    let mut oldest_protected: Option<u64> = None;
    let mut i = 0usize;
    while i < 3 {
        if let Some(p) = protected[i] {
            oldest_protected = Some(match oldest_protected {
                Some(cur) => cur.min(p),
                None => p,
            });
        }
        i = i.wrapping_add(1);
    }
    let Some(oldest) = oldest_protected else {
        return;
    };
    let Some(upper) = oldest.checked_sub(1) else {
        return;
    };
    if upper == 0 {
        return;
    }

    // Legacy sweep: reclaim pre-fix blobs accumulated from epoch 1 up to 4,095.
    let legacy_end = upper.min(LEGACY_EPOCH_SWEEP_MAX);
    let mut ep = 1u64;
    while ep <= legacy_end {
        epoch_commit::free_epoch_blob_pair(ep);
        ep = ep.wrapping_add(1);
    }

    // Constant-cost catch-up sweep just below `oldest` (handles evicted pairs
    // whose in-RAM removal was not persisted before shutdown/reboot).
    let catchup_start = oldest
        .saturating_sub(CATCHUP_EPOCH_SWEEP_WINDOW)
        .max(1)
        .max(legacy_end.saturating_add(1));
    let mut ep = catchup_start;
    while ep <= upper {
        epoch_commit::free_epoch_blob_pair(ep);
        ep = ep.wrapping_add(1);
    }
}

/// Restores the active epoch counter and last committed slot from disk at boot,
/// then performs best-effort in-RAM cleanup of stale epoch blobs.
fn restore_epoch_at_boot() -> ExofsResult<()> {
    if !virtio_adapter::has_global_disk() {
        return Ok(());
    }

    // Use the same disk size source as the write path (`next_epoch_slot`).
    let disk_size = virtio_adapter::default_global_disk_size_bytes();
    let slots = epoch_commit::read_all_epoch_slots();

    let mut best: Option<SlotInfo> = None;
    let mut i = 0usize;
    while i < 3 {
        match slots[i] {
            SlotReadOutcome::Valid { offset, epoch_id } => {
                if best.map_or(true, |b| epoch_id > b.epoch_id) {
                    best = Some(SlotInfo { offset, epoch_id });
                }
            }
            SlotReadOutcome::Empty | SlotReadOutcome::Absent => {}
            SlotReadOutcome::InvalidMagic => {
            }
            SlotReadOutcome::BadChecksum => {
            }
            SlotReadOutcome::IoError => {
            }
        }
        i = i.wrapping_add(1);
    }

    let sb_epoch = read_superblock_epoch(disk_size);
    let best_slot_epoch = best.map_or(0, |b| b.epoch_id);
    let restored = best_slot_epoch.max(sb_epoch);
    if restored > 0 {
        epoch_commit::set_current_epoch(restored);
        if let Some(b) = best {
            epoch_commit::set_last_committed_slot(b.offset.0);
        }
    }
    // else: virgin disk, epoch stays at its default initial value (1).

    cleanup_legacy_epoch_blobs(&slots);
    Ok(())
}

/// Entry point called by `lifecycle.rs` during ExoFS init.
///
/// With a global block device: loads the object catalog and restores the active
/// epoch and slot from disk using the registered device's actual capacity.
/// Without a disk (ramdisk-only / blank mode): returns Ok(()) immediately.
pub fn boot_recovery_sequence() -> ExofsResult<()> {
    // DIAGNOSTIC-BOOT-FS: bypass recovery when debugging virtio triple fault.
    if option_env!("EXO_SKIP_RECOVERY").is_some() {
        return Ok(());
    }
    if !virtio_adapter::has_global_disk() {
        return Ok(()); // No disk — ramdisk/blank mode.
    }
    if let Err(e) = object_store::load_catalog_from_global_disk() {
        crate::fs::exofs::platform::boot_trace_pair(b'#', b'C');
        return Err(e);
    }
    if let Err(e) = object_store::resume_pending_zeros() {
        crate::fs::exofs::platform::boot_trace_pair(b'#', b'C');
        return Err(e);
    }
    restore_epoch_at_boot()?;
    // Only space is at stake: the system starts even if this record cannot be read.
    if blob_names::restore_waiting().is_err() {
        crate::fs::exofs::platform::boot_trace_pair(b'#', b'W');
    }
    let is_catalog_damaged = object_store::contents_salvaged() != 0;
    let has_all_rights = attributes::restore(is_catalog_damaged)?;
    if is_catalog_damaged {
        repair_after_salvage();
    }
    if !has_all_rights {
        // Before anybody runs: a private file must not become everybody's.
        super::check::lock_files_without_rights()?;
        crate::arch::x86_64::terminal::debug_write(b"exofs: the rights were damaged: files are kept for their owner, or for root\n");
    }
    crate::security::activity::on_disk::restore();
    Ok(())
}

/// Both copies of the catalog were damaged, and its contents have been found again one by one: some
/// names may lead to those that have not.
fn repair_after_salvage() {
    let mut text = alloc::format!("exofs: the catalog was damaged, {} contents found again\n", object_store::contents_salvaged()).into_bytes();
    let mut result = super::check::run(Some(true), &mut text);
    while matches!(result, Ok(false)) {
        result = super::check::run(None, &mut text);
    }
    if let Err(error) = result {
        text.extend_from_slice(alloc::format!("exofs: repair stopped: {error:?}\n").as_bytes());
    }
    crate::arch::x86_64::terminal::debug_write(&text);
}

// ── Unit tests ───────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_boot_recovery_sequence() {
        let r = boot_recovery_sequence();
        assert!(r.is_ok());
    }

    #[test]
    fn test_boot_recovery_sequence_blank_disk() {
        // Install a blank mock disk: 2048 blocks * 512 B = 1 MiB.
        let _dev = crate::fs::exofs::tests::support::install_mock_disk(512, 2048);
        // Blank disk (zeroed header) — catalog load succeeds with Ok(None).
        let r = boot_recovery_sequence();
        virtio_adapter::clear_global_disk_for_test();
        assert!(r.is_ok());
    }
}
