//! boot_recovery.rs — ExoFS block device abstraction and boot sequence (no_std).
//!
//! Defines the `BlockDevice` trait used by storage drivers and the
//! `boot_recovery_sequence` entry point invoked during ExoFS initialization.

use crate::fs::exofs::core::{ExofsError, ExofsResult};
use crate::fs::exofs::storage::virtio_adapter;
use crate::fs::exofs::syscall::object_store;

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

/// Entry point called by `lifecycle.rs` during ExoFS init.
///
/// With a global block device: validates size, then loads the object catalog.
/// Without a disk (ramdisk-only / blank mode): returns Ok(()) immediately.
pub fn boot_recovery_sequence(disk_size_bytes: u64) -> ExofsResult<()> {
    // DIAGNOSTIC-BOOT-FS: bypass recovery when debugging virtio triple fault.
    if option_env!("EXO_SKIP_RECOVERY").is_some() {
        return Ok(());
    }
    match virtio_adapter::with_global_disk(|device| {
        let device_size = device
            .total_blocks()
            .saturating_mul(device.block_size() as u64);
        if disk_size_bytes != 0 && disk_size_bytes > device_size {
            return Err(ExofsError::InvalidSize);
        }
        Ok(())
    }) {
        Ok(()) => {
            // Disk present, size OK. Load object catalog.
            // Errors are intentionally ignored: on a blank disk the catalog
            // does not exist yet — formatting happens after boot_recovery_sequence.
            // This `let _ =` preserves the existing behavior.
            let _ = object_store::load_catalog_from_global_disk();
            Ok(())
        }
        Err(ExofsError::Resource) => Ok(()), // No disk — ramdisk/blank mode.
        Err(err) => Err(err),                // InvalidSize, etc.
    }
}

// ── Unit tests ───────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_boot_recovery_sequence() {
        let r = boot_recovery_sequence(1024 * 1024);
        assert!(r.is_ok());
    }

    #[test]
    fn test_boot_recovery_sequence_invalid_size() {
        // Install a 1-block mock disk (4 KiB total).
        let _dev = crate::fs::exofs::tests::support::install_mock_disk(4096, 1);
        // Request a size larger than the device.
        let r = boot_recovery_sequence(u64::MAX);
        virtio_adapter::clear_global_disk_for_test();
        assert!(matches!(r, Err(ExofsError::InvalidSize)));
    }

    #[test]
    fn test_boot_recovery_sequence_blank_disk() {
        // Install a blank mock disk: 2048 blocks * 512 B = 1 MiB.
        let _dev = crate::fs::exofs::tests::support::install_mock_disk(512, 2048);
        // Size within device capacity — catalog load fails (blank), error ignored.
        let r = boot_recovery_sequence(512 * 2048);
        virtio_adapter::clear_global_disk_for_test();
        assert!(r.is_ok());
    }
}
