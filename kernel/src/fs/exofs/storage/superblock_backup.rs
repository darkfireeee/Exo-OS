// kernel/src/fs/exofs/storage/superblock_backup.rs
//
// ═══════════════════════════════════════════════════════════════════════════════
// ExoFS Superblock Mirror Management — write, read, recovery
// Ring 0 · no_std · Exo-OS
// ═══════════════════════════════════════════════════════════════════════════════
//
// ExoFS maintains 3 copies of the superblock for fault tolerance:
//   1. Offset 0            -> Primary SuperBlock (SB_PRIMARY_OFFSET)
//   2. Offset 12 KB        -> Mirror SuperBlock (SB_MIRROR_12K_OFFSET)
//   3. disk_size - 4 KB    -> Final Mirror SuperBlock
//
// Robustness protocol:
// - BACKUP-01 : all 3 copies are written on each superblock commit.
// - BACKUP-02 : recovery reads all 3 mirrors, picks the most recent valid one.
// - BACKUP-03 : if at least 1 mirror is valid, mount succeeds.
//
// Rules enforced:
// - ARITH-01 : checked_add/sub for offsets.
// - WRITE-02 : bytes_written verification after each write.
// - HDR-03   : verify() before accessing fields of a read superblock.

use core::mem::{size_of, MaybeUninit};

use crate::fs::exofs::core::{DiskOffset, ExofsError, ExofsResult};
use crate::fs::exofs::storage::layout::{
    superblock_mirror_12k, superblock_mirror_end, superblock_mirror_offsets, superblock_primary,
};
use crate::fs::exofs::storage::storage_stats::STORAGE_STATS;
use crate::fs::exofs::storage::superblock::{ExoSuperblockDisk, SUPERBLOCK_DISK_SIZE};

// ─────────────────────────────────────────────────────────────────────────────
// MirrorIndex — identifier of a mirror
// ─────────────────────────────────────────────────────────────────────────────

/// Identifier of one of the 3 superblock mirrors.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum MirrorIndex {
    Primary = 0,
    Mirror12k = 1,
    MirrorEnd = 2,
}

impl MirrorIndex {
    /// Human-readable name for logs.
    pub fn name(self) -> &'static str {
        match self {
            MirrorIndex::Primary => "primary@0",
            MirrorIndex::Mirror12k => "mirror@12KB",
            MirrorIndex::MirrorEnd => "mirror@end-4KB",
        }
    }

    /// All 3 mirrors as an array.
    pub fn all() -> [MirrorIndex; 3] {
        [
            MirrorIndex::Primary,
            MirrorIndex::Mirror12k,
            MirrorIndex::MirrorEnd,
        ]
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// MirrorStatus — state of a mirror after read/verification
// ─────────────────────────────────────────────────────────────────────────────

/// Verification result for a superblock mirror.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum MirrorStatus {
    /// Valid mirror (magic + checksum OK).
    Valid,
    /// Invalid magic.
    BadMagic,
    /// Incorrect checksum.
    BadChecksum,
    /// I/O error during read.
    IoError,
    /// Incompatible format version.
    IncompatibleVersion,
    /// Mirror intentionally skipped (e.g. reserved zone occupied by a live blob).
    Skipped,
}

impl MirrorStatus {
    #[inline]
    pub fn is_valid(self) -> bool {
        matches!(self, MirrorStatus::Valid)
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// MirrorReadResult — result of reading a mirror
// ─────────────────────────────────────────────────────────────────────────────

/// Result of reading a SuperBlock mirror.
#[derive(Clone)]
pub struct MirrorReadResult {
    pub index: MirrorIndex,
    pub offset: DiskOffset,
    pub status: MirrorStatus,
    /// Superblock contents (valid only if status == Valid).
    pub data: ExoSuperblockDisk,
}

// ─────────────────────────────────────────────────────────────────────────────
// Writing mirrors
// ─────────────────────────────────────────────────────────────────────────────

/// Writes the superblock to all 3 mirror offsets.
///
/// # Protocol BACKUP-01
/// - All 3 mirrors are written in order: primary -> 12KB -> end.
/// - If a mirror write fails, the operation continues.
/// - Returns `Ok(())` if at least 1 mirror was written successfully.
/// - Returns `Err(IoError)` only if all 3 mirrors failed.
///
/// # Rule WRITE-02
/// Verifies that bytes_written == size_of::<ExoSuperblockDisk>() after each write.
pub fn write_superblock_mirrors(
    sb: &ExoSuperblockDisk,
    disk_size: u64,
    skip_mirror_end: bool,
    write_fn: &dyn Fn(&[u8], DiskOffset) -> ExofsResult<usize>,
) -> ExofsResult<u8> {
    let offsets = superblock_mirror_offsets(disk_size)?;
    let sb_size = size_of::<ExoSuperblockDisk>();
    let bytes = sb.as_bytes();

    let mut ok_count: u8 = 0;

    for (idx, offset) in offsets.iter().enumerate() {
        if idx == 2 && skip_mirror_end {
            continue;
        }
        match write_fn(&bytes, *offset) {
            Ok(n) if n == sb_size => {
                ok_count += 1;
                STORAGE_STATS.inc_sb_commit();
            }
            Ok(n) => {
                // RULE WRITE-02: partial write = error.
                let _ = n; // partial write
                STORAGE_STATS.inc_sb_commit_error();
                STORAGE_STATS.inc_io_error();
            }
            Err(_) => {
                STORAGE_STATS.inc_sb_commit_error();
                STORAGE_STATS.inc_io_error();
            }
        }
        let _ = idx; // for future logging
    }

    if ok_count == 0 {
        Err(ExofsError::IoError)
    } else {
        Ok(ok_count)
    }
}

/// Writes only the primary mirror (offset 0).
///
/// Used during a fast commit where only the primary is updated.
pub fn write_primary_superblock(
    sb: &ExoSuperblockDisk,
    write_fn: &dyn Fn(&[u8], DiskOffset) -> ExofsResult<usize>,
) -> ExofsResult<()> {
    let sb_size = size_of::<ExoSuperblockDisk>();
    let bytes = sb.as_bytes();
    let n = write_fn(&bytes, superblock_primary())?;
    if n != sb_size {
        return Err(ExofsError::PartialWrite);
    }
    STORAGE_STATS.inc_sb_commit();
    Ok(())
}

/// Synchronizes only the secondary mirrors from the primary.
///
/// Used after a recovery or fsck.
pub fn sync_secondary_mirrors(
    sb: &ExoSuperblockDisk,
    disk_size: u64,
    write_fn: &dyn Fn(&[u8], DiskOffset) -> ExofsResult<usize>,
) -> ExofsResult<()> {
    let sb_size = size_of::<ExoSuperblockDisk>();
    let bytes = sb.as_bytes();

    let mirror_12k = superblock_mirror_12k();
    let mirror_end = superblock_mirror_end(disk_size)?;

    let ok1 = write_fn(&bytes, mirror_12k)
        .map(|n| n == sb_size)
        .unwrap_or(false);
    let ok2 = write_fn(&bytes, mirror_end)
        .map(|n| n == sb_size)
        .unwrap_or(false);

    if ok1 || ok2 {
        STORAGE_STATS.inc_sb_mirror_restore();
        Ok(())
    } else {
        Err(ExofsError::IoError)
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Reading and verifying mirrors
// ─────────────────────────────────────────────────────────────────────────────

/// Reads a single superblock mirror from disk.
///
/// # Rule HDR-03
/// verify() is called before any access to superblock fields.
pub fn read_superblock_mirror(
    index: MirrorIndex,
    offset: DiskOffset,
    read_fn: &dyn Fn(DiskOffset, &mut [u8]) -> ExofsResult<usize>,
) -> MirrorReadResult {
    let sb_size = size_of::<ExoSuperblockDisk>();
    let mut buf = [0u8; SUPERBLOCK_DISK_SIZE];

    // Read from disk.
    let n = match read_fn(offset, &mut buf[..sb_size]) {
        Ok(n) => n,
        Err(_) => {
            STORAGE_STATS.inc_io_error();
            return MirrorReadResult {
                index,
                offset,
                status: MirrorStatus::IoError,
                data: zeroed_superblock_disk(),
            };
        }
    };

    if n != sb_size {
        STORAGE_STATS.inc_io_error();
        return MirrorReadResult {
            index,
            offset,
            status: MirrorStatus::IoError,
            data: zeroed_superblock_disk(),
        };
    }

    // Parse superblock from buffer.
    // SAFETY: buf is aligned and sufficiently large.
    let sb: ExoSuperblockDisk =
        unsafe { core::ptr::read(buf.as_ptr() as *const ExoSuperblockDisk) };

    // RULE HDR-03: verify before accessing fields.
    let status = match sb.verify() {
        Ok(()) => {
            STORAGE_STATS.inc_checksum_ok();
            MirrorStatus::Valid
        }
        Err(ExofsError::InvalidMagic) | Err(ExofsError::BadMagic) => {
            STORAGE_STATS.inc_checksum_error();
            MirrorStatus::BadMagic
        }
        Err(ExofsError::ChecksumMismatch) => {
            STORAGE_STATS.inc_checksum_error();
            MirrorStatus::BadChecksum
        }
        Err(_) => {
            STORAGE_STATS.inc_checksum_error();
            MirrorStatus::IncompatibleVersion
        }
    };

    MirrorReadResult {
        index,
        offset,
        status,
        data: sb,
    }
}

/// Reads all 3 mirrors and returns their results.
/// When `skip_mirror_end` is true, the final mirror is not read and is reported
/// as `MirrorStatus::Skipped`.
pub fn read_all_mirrors(
    disk_size: u64,
    skip_mirror_end: bool,
    read_fn: &dyn Fn(DiskOffset, &mut [u8]) -> ExofsResult<usize>,
) -> ExofsResult<[MirrorReadResult; 3]> {
    let offsets = superblock_mirror_offsets(disk_size)?;

    let r0 = read_superblock_mirror(MirrorIndex::Primary, offsets[0], read_fn);
    let r1 = read_superblock_mirror(MirrorIndex::Mirror12k, offsets[1], read_fn);
    let r2 = if skip_mirror_end {
        MirrorReadResult {
            index: MirrorIndex::MirrorEnd,
            offset: offsets[2],
            status: MirrorStatus::Skipped,
            data: zeroed_superblock_disk(),
        }
    } else {
        read_superblock_mirror(MirrorIndex::MirrorEnd, offsets[2], read_fn)
    };

    Ok([r0, r1, r2])
}

// ─────────────────────────────────────────────────────────────────────────────
// Recovery — choose the best mirror
// ─────────────────────────────────────────────────────────────────────────────

/// Result of selecting the best mirror.
pub struct MirrorRecoveryResult {
    /// Index of the selected mirror (most recent valid).
    pub selected: MirrorIndex,
    /// Recovered superblock.
    pub superblock: ExoSuperblockDisk,
    /// Number of valid mirrors.
    pub valid_count: u8,
    /// Number of corrupted mirrors.
    pub corrupt_count: u8,
}

/// Selects the best mirror among the 3 results.
///
/// Strategy (BACKUP-02):
/// - Among valid mirrors, chooses the one with the highest `epoch_current`.
/// - If no mirror is valid, returns `Err(CorruptFilesystem)`.
pub fn select_best_mirror(results: &[MirrorReadResult; 3]) -> ExofsResult<MirrorRecoveryResult> {
    let mut valid_count: u8 = 0;
    let mut corrupt_count: u8 = 0;
    let mut best: Option<usize> = None;

    for (i, r) in results.iter().enumerate() {
        if r.status.is_valid() {
            valid_count += 1;
            // Pick the mirror with the highest epoch.
            match best {
                None => {
                    best = Some(i);
                }
                Some(prev) => {
                    if r.data.epoch_current > results[prev].data.epoch_current {
                        best = Some(i);
                    }
                }
            }
        } else if matches!(r.status, MirrorStatus::Skipped) {
            // Skipped mirror (occupied by a live blob) is neither valid nor corrupt.
        } else {
            corrupt_count += 1;
        }
    }

    match best {
        None => Err(ExofsError::CorruptFilesystem),
        Some(idx) => {
            if corrupt_count > 0 {
                STORAGE_STATS.inc_sb_mirror_restore();
            }
            Ok(MirrorRecoveryResult {
                selected: results[idx].index,
                superblock: results[idx].data,
                valid_count,
                corrupt_count,
            })
        }
    }
}

/// Reads all mirrors and returns the best superblock.
///
/// Combines `read_all_mirrors` + `select_best_mirror` in a single operation.
pub fn recover_superblock(
    disk_size: u64,
    skip_mirror_end: bool,
    read_fn: &dyn Fn(DiskOffset, &mut [u8]) -> ExofsResult<usize>,
) -> ExofsResult<MirrorRecoveryResult> {
    let results = read_all_mirrors(disk_size, skip_mirror_end, read_fn)?;
    select_best_mirror(&results)
}

// ─────────────────────────────────────────────────────────────────────────────
// Cross-validation of mirrors
// ─────────────────────────────────────────────────────────────────────────────

/// Checks that the 3 valid mirrors are consistent with each other.
///
/// Two superblocks are consistent if:
/// - Their `uuid` is identical.
/// - Their `disk_size_bytes` is identical.
/// - Their `heap_start` is identical.
pub fn cross_validate_mirrors(results: &[MirrorReadResult; 3]) -> bool {
    let valid: alloc::vec::Vec<&MirrorReadResult> =
        results.iter().filter(|r| r.status.is_valid()).collect();

    if valid.len() < 2 {
        return true; // Not enough mirrors to compare — accepted.
    }

    let ref0 = valid[0];
    for other in valid.iter().skip(1) {
        if other.data.uuid != ref0.data.uuid {
            return false;
        }
        if other.data.disk_size_bytes != ref0.data.disk_size_bytes {
            return false;
        }
        if other.data.heap_start != ref0.data.heap_start {
            return false;
        }
    }
    true
}

/// Returns the number of valid mirrors among the 3.
pub fn count_valid_mirrors(results: &[MirrorReadResult; 3]) -> u8 {
    results.iter().filter(|r| r.status.is_valid()).count() as u8
}

// ─────────────────────────────────────────────────────────────────────────────
// Internal utilities
// ─────────────────────────────────────────────────────────────────────────────

/// Returns a zeroed ExoSuperblockDisk (used for I/O errors).
fn zeroed_superblock_disk() -> ExoSuperblockDisk {
    let mut sb = MaybeUninit::<ExoSuperblockDisk>::uninit();
    // SAFETY: ExoSuperblockDisk is a plain type (#[repr(C)], no Drop).
    unsafe {
        core::ptr::write_bytes(
            sb.as_mut_ptr() as *mut u8,
            0,
            size_of::<ExoSuperblockDisk>(),
        );
        sb.assume_init()
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Unit tests
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    // use crate::fs::exofs::storage::layout::HEAP_START_OFFSET;

    #[test]
    fn test_mirror_index_all() {
        let all = MirrorIndex::all();
        assert_eq!(all.len(), 3);
    }

    #[test]
    fn test_mirror_status_is_valid() {
        assert!(MirrorStatus::Valid.is_valid());
        assert!(!MirrorStatus::BadMagic.is_valid());
        assert!(!MirrorStatus::BadChecksum.is_valid());
        assert!(!MirrorStatus::IoError.is_valid());
    }

    #[test]
    fn test_select_best_mirror_all_invalid() {
        let mk = |idx, status| MirrorReadResult {
            index: idx,
            offset: DiskOffset(0),
            status,
            data: zeroed_superblock_disk(),
        };
        let results = [
            mk(MirrorIndex::Primary, MirrorStatus::BadMagic),
            mk(MirrorIndex::Mirror12k, MirrorStatus::BadChecksum),
            mk(MirrorIndex::MirrorEnd, MirrorStatus::IoError),
        ];
        assert!(select_best_mirror(&results).is_err());
    }

    #[test]
    fn test_count_valid_mirrors() {
        let mk = |idx, status| MirrorReadResult {
            index: idx,
            offset: DiskOffset(0),
            status,
            data: zeroed_superblock_disk(),
        };
        let results = [
            mk(MirrorIndex::Primary, MirrorStatus::Valid),
            mk(MirrorIndex::Mirror12k, MirrorStatus::BadChecksum),
            mk(MirrorIndex::MirrorEnd, MirrorStatus::Valid),
        ];
        assert_eq!(count_valid_mirrors(&results), 2);
    }
}
