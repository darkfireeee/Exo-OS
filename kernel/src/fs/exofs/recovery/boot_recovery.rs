//! boot_recovery.rs — ExoFS block device abstraction and boot sequence (no_std).
//!
//! Defines the `BlockDevice` trait used by storage drivers and the
//! `boot_recovery_sequence` entry point invoked during ExoFS initialization.

use crate::fs::exofs::core::ExofsResult;
use crate::fs::exofs::platform::boot_trace_pair;
use crate::fs::exofs::store;
use crate::fs::exofs::syscall::attributes;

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

/// Entry point called by `lifecycle.rs` during ExoFS init: reads what the disk has, and repairs it if a part is lost.
///
/// Without a disk (ramdisk-only / blank mode), files live in memory.
pub fn boot_recovery_sequence() -> ExofsResult<()> {
    let mounted = store::mounted().inspect_err(|error| {
        boot_trace_pair(b'#', b'C');
        let text = alloc::format!("exofs: {error}: this disk cannot be used, and nothing is written on it\n");
        crate::arch::x86_64::terminal::debug_write(text.as_bytes());
    })?;
    let Some(store) = mounted else { return Ok(()) };
    attributes::restore(&store);
    let damaged = store.damaged();
    if damaged != 0 {
        // Before anybody runs: a private file must not become everybody's.
        super::check::lock_files_without_rights()?;
        repair(damaged);
    }
    crate::security::activity::on_disk::restore();
    Ok(())
}

/// Some records are lost, in both copies: names may lead to nothing, and contents may have no name.
fn repair(damaged: u64) {
    let mut text = alloc::format!("exofs: the disk was damaged, {damaged} parts of its lists are lost\n").into_bytes();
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
        // Nothing is written on it before the first save.
        let r = boot_recovery_sequence();
        crate::fs::exofs::storage::virtio_adapter::clear_global_disk_for_test();
        assert!(r.is_ok());
    }
}
