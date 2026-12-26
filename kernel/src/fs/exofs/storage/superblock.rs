//! superblock.rs — ExoFS Superblock: on-disk structure + in-memory management
//!
//! Spec rules:
//!   ONDISK-03 : AtomicXxx FORBIDDEN in #[repr(C)] structs
//!   HDR-03    : verify magic + checksum BEFORE accessing any fields
//!   BACKUP-01 : 3 mirrors written on every commit
//!   BACKUP-02 : recovery selects the mirror with the highest epoch_current
//!   WRITE-02  : verify bytes_written after each disk write
//!   ARITH-02  : checked_add before any offset calculation

extern crate alloc;

#[cfg(test)]
use crate::fs::exofs::core::DiskOffset;
use crate::fs::exofs::core::blob_id::blake3_hash;
use crate::fs::exofs::core::{ExofsError, ExofsResult};
#[cfg(test)]
use crate::fs::exofs::storage::layout::{BLOCK_SIZE, HEAP_START_OFFSET};
use crate::fs::exofs::storage::storage_stats::STORAGE_STATS;

// ─────────────────────────────────────────────────────────────
// Constants
// ─────────────────────────────────────────────────────────────

/// ExoFS Magic: "EXOF"
pub const EXOFS_MAGIC: u32 = 0x4558_4F46;

/// Format major version
pub const FORMAT_VERSION_MAJOR: u16 = 1;

/// Format minor version
#[cfg(test)]
pub const FORMAT_VERSION_MINOR: u16 = 0;

/// Size of the on-disk superblock structure: 512 bytes (1/8 of BLOCK_SIZE).
pub const SUPERBLOCK_DISK_SIZE: usize = 512;

/// Number of superblock mirrors (BACKUP-01)
#[cfg(test)]
pub const SB_MIRROR_COUNT: usize = 3;

/// Primary mirror offset (block 0)
#[cfg(test)]
pub const SB_PRIMARY_OFFSET: u64 = 0;

/// Secondary mirror offset (block 3 = 12 KB)
#[cfg(test)]
pub const SB_SECONDARY_OFFSET: u64 = 3 * BLOCK_SIZE as u64;

/// Tertiary mirror offset (disk end - 4 KB)
#[cfg(test)]
pub const SB_TERTIARY_RELATIVE: u64 = BLOCK_SIZE as u64; // relative to end

/// Minimum supported disk size (16 MiB)
pub const MIN_DISK_SIZE: u64 = 16 * 1024 * 1024;

/// Maximum volume name length
pub const VOLUME_NAME_LEN: usize = 64;

// ─────────────────────────────────────────────────────────────
// Compatibility flags
// ─────────────────────────────────────────────────────────────

/// Incompatible flags (prevent mounting if unsupported).
/// RULE FS-10 (V-31): EXO_BLAKE3 | EXO_DELAYED | EXO_REFLINK mandatory.
pub mod incompat_flags {
    /// Encryption enabled on the volume.
    pub const ENCRYPTION: u64 = 1 << 2;
    /// RULE FS-10: Blake3 checksums on all ExoFS writes.
    pub const EXO_BLAKE3: u64 = 1 << 3;
    /// RULE FS-10: delayed allocation (blocks allocated at writeback, never at write).
    pub const EXO_DELAYED: u64 = 1 << 4;
    /// RULE FS-10: reflink (shared copy-on-write of blocks).
    pub const EXO_REFLINK: u64 = 1 << 5;
    /// Mandatory combination for any new ExoFS volume (FS-10).
    pub const REQUIRED: u64 = EXO_BLAKE3 | EXO_DELAYED | EXO_REFLINK;
}

// ─────────────────────────────────────────────────────────────
// On-disk structure (repr(C) — no AtomicXxx — ONDISK-03)
// ─────────────────────────────────────────────────────────────

/// ExoFS superblock as written on disk.
///
/// Precisely SUPERBLOCK_DISK_SIZE bytes (512B), aligned to BLOCK_SIZE.
/// No AtomicXxx — ONDISK-03.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct ExoSuperblockDisk {
    /// Magic "EXOF" — verified FIRST (HDR-03)
    pub magic: u32,
    /// Format major version
    pub version_major: u16,
    /// Format minor version
    pub version_minor: u16,
    /// Incompatible flags
    pub incompat_flags: u64,
    /// Compatible flags
    pub compat_flags: u64,
    /// Total disk size in bytes
    pub disk_size_bytes: u64,
    /// Heap start offset
    pub heap_start: u64,
    /// Heap end offset
    pub heap_end: u64,
    /// Secondary mirror offset
    pub secondary_sb_offset: u64,
    /// Tertiary mirror offset
    pub tertiary_sb_offset: u64,
    /// Creation timestamp (Unix epoch seconds)
    pub created_at: u64,
    /// Volume UUID (16 bytes)
    pub uuid: [u8; 16],
    /// Volume name (UTF-8 null-padded)
    pub volume_name: [u8; VOLUME_NAME_LEN],
    /// Block size
    pub block_size: u32,
    /// Current mirror index (0-2) — used for rotation
    pub mirror_index: u8,
    /// _padding
    pub _pad0: [u8; 3],
    /// Object count at last commit
    pub object_count: u64,
    /// Physical blob count
    pub blob_count: u64,
    /// Approximate free bytes
    pub free_bytes: u64,
    /// Current epoch (incremented on each commit)
    pub epoch_current: u64,
    /// Epoch of the last fsck
    pub last_fsck_epoch: u64,
    /// Timestamp of the last commit
    pub last_commit_time: u64,
    /// _padding to reach 480 bytes before checksum
    pub _pad1: [u8; 272],
    /// Blake3 checksum over the first 480 bytes
    pub checksum: [u8; 32],
}

const _: () = assert!(
    core::mem::size_of::<ExoSuperblockDisk>() == SUPERBLOCK_DISK_SIZE,
    "ExoSuperblockDisk doit faire exactement 512 octets"
);

impl ExoSuperblockDisk {
    /// Computes the Blake3 checksum over the first SUPERBLOCK_DISK_SIZE - 32 bytes
    pub fn compute_checksum(&self) -> [u8; 32] {
        let body_len = SUPERBLOCK_DISK_SIZE - 32;
        let mut body = [0u8; SUPERBLOCK_DISK_SIZE - 32];
        // SAFETY: ExoSuperblockDisk is #[repr(C)] and size is verified
        // by const assert; we only copy the prefix without the checksum.
        unsafe {
            core::ptr::copy_nonoverlapping(
                self as *const Self as *const u8,
                body.as_mut_ptr(),
                body_len,
            );
        }
        blake3_hash(&body)
    }

    /// HDR-03: Verifies magic FIRST, then the checksum
    pub fn verify(&self) -> ExofsResult<()> {
        if self.magic != EXOFS_MAGIC {
            return Err(ExofsError::BadMagic);
        }
        if self.version_major != FORMAT_VERSION_MAJOR {
            return Err(ExofsError::InvalidArgument);
        }
        let expected = self.compute_checksum();
        let mut diff: u8 = 0;
        for i in 0..32 {
            diff |= expected[i] ^ self.checksum[i];
        }
        if diff != 0 {
            STORAGE_STATS.inc_checksum_error();
            return Err(ExofsError::ChecksumMismatch);
        }
        let missing_required = incompat_flags::REQUIRED & !self.incompat_flags;
        if missing_required != 0 {
            return Err(ExofsError::IncompatibleVersion);
        }
        STORAGE_STATS.inc_checksum_ok();
        Ok(())
    }

    /// Finalizes the superblock: computes and injects the checksum
    pub fn finalize(&mut self) {
        self.checksum = self.compute_checksum();
    }

    /// Creates an initialized superblock for a new volume
    #[cfg(test)]
    pub fn new_volume(
        disk_size_bytes: u64,
        volume_name: &[u8],
        uuid: [u8; 16],
        created_at: u64,
    ) -> Self {
        let secondary_offset = SB_SECONDARY_OFFSET;
        let tertiary_offset = disk_size_bytes.saturating_sub(SB_TERTIARY_RELATIVE);
        let heap_end = disk_size_bytes.saturating_sub(2 * BLOCK_SIZE as u64);

        let mut name_buf = [0u8; VOLUME_NAME_LEN];
        let copy_len = volume_name.len().min(VOLUME_NAME_LEN);
        name_buf[..copy_len].copy_from_slice(&volume_name[..copy_len]);

        let mut sb = Self {
            magic: EXOFS_MAGIC,
            version_major: FORMAT_VERSION_MAJOR,
            version_minor: FORMAT_VERSION_MINOR,
            incompat_flags: incompat_flags::REQUIRED, // FS-10: EXO_BLAKE3|EXO_DELAYED|EXO_REFLINK mandatory
            compat_flags: 0,
            disk_size_bytes,
            heap_start: HEAP_START_OFFSET as u64,
            heap_end,
            secondary_sb_offset: secondary_offset,
            tertiary_sb_offset: tertiary_offset,
            created_at,
            uuid,
            volume_name: name_buf,
            block_size: BLOCK_SIZE as u32,
            mirror_index: 0,
            _pad0: [0u8; 3],
            object_count: 0,
            blob_count: 0,
            free_bytes: heap_end.saturating_sub(HEAP_START_OFFSET as u64),
            epoch_current: 1,
            last_fsck_epoch: 0,
            last_commit_time: created_at,
            _pad1: [0u8; 272],
            checksum: [0u8; 32],
        };

        sb.finalize();
        sb
    }

    /// Returns the raw bytes
    pub fn as_bytes(&self) -> [u8; SUPERBLOCK_DISK_SIZE] {
        let mut out = [0u8; SUPERBLOCK_DISK_SIZE];
        // SAFETY: ExoSuperblockDisk is #[repr(C)] and `out` has the exact
        // size verified by const assert.
        unsafe {
            core::ptr::copy_nonoverlapping(
                self as *const Self as *const u8,
                out.as_mut_ptr(),
                SUPERBLOCK_DISK_SIZE,
            );
        }
        out
    }

    /// Parses from a buffer
    pub fn from_bytes(buf: &[u8]) -> ExofsResult<ExoSuperblockDisk> {
        if buf.len() < SUPERBLOCK_DISK_SIZE {
            return Err(ExofsError::InvalidSize);
        }
        // SAFETY: size verified, repr(C)
        let sb: ExoSuperblockDisk =
            unsafe { core::ptr::read_unaligned(buf.as_ptr() as *const ExoSuperblockDisk) };
        Ok(sb)
    }
}

// ─────────────────────────────────────────────────────────────
// SuperblockManager — in-memory management with mirrors
// ─────────────────────────────────────────────────────────────

/// State of the SuperblockManager
#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SbManagerState {
    Uninitialized,
    Mounted,
    Dirty,
    Shutdown,
}

// ─────────────────────────────────────────────────────────────
// Utilities
// ─────────────────────────────────────────────────────────────

/// Computes the 3 mirror offsets for a given disk size
#[cfg(test)]
pub fn superblock_mirror_offsets(disk_size: u64) -> [DiskOffset; SB_MIRROR_COUNT] {
    [
        DiskOffset(SB_PRIMARY_OFFSET),
        DiskOffset(SB_SECONDARY_OFFSET),
        DiskOffset(disk_size.saturating_sub(SB_TERTIARY_RELATIVE)),
    ]
}

// ─────────────────────────────────────────────────────────────
// Unit tests
// ─────────────────────────────────────────────────────────────

#[cfg(test)]
use crate::fs::exofs::test_support::TestUnwrapExt;
#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    const TEST_DISK: u64 = 32 * 1024 * 1024; // 32 MiB

    fn make_disk(size: usize) -> Vec<u8> {
        vec![0u8; size]
    }

    #[test]
    fn superblock_disk_size() {
        assert_eq!(
            core::mem::size_of::<ExoSuperblockDisk>(),
            SUPERBLOCK_DISK_SIZE
        );
    }

    #[test]
    fn new_volume_valid_checksum() {
        let sb = ExoSuperblockDisk::new_volume(TEST_DISK, b"TestVol", [0u8; 16], 12345);
        assert!(sb.verify().is_ok());
    }

    #[test]
    fn bad_magic_detected_first() {
        let mut sb = ExoSuperblockDisk::new_volume(TEST_DISK, b"Test", [0u8; 16], 0);
        sb.magic = 0xDEAD_BEEF;
        assert!(matches!(sb.verify(), Err(ExofsError::BadMagic)));
    }

    #[test]
    fn checksum_mismatch_detected() {
        let mut sb = ExoSuperblockDisk::new_volume(TEST_DISK, b"Test", [0u8; 16], 0);
        sb.epoch_current = 42; // modify a field WITHOUT recomputing checksum
        assert!(matches!(sb.verify(), Err(ExofsError::ChecksumMismatch)));
    }

    #[test]
    fn missing_required_incompat_flags_rejected() {
        let mut sb = ExoSuperblockDisk::new_volume(TEST_DISK, b"Flags", [0u8; 16], 0);
        sb.incompat_flags &= !incompat_flags::EXO_DELAYED;
        sb.finalize();
        assert!(matches!(sb.verify(), Err(ExofsError::IncompatibleVersion)));
    }
}
