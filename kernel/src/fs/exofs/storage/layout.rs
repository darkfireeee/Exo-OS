// kernel/src/fs/exofs/storage/layout.rs
//
// ═══════════════════════════════════════════════════════════════════════════════
// ExoFS Disk Layout — fixed offsets, zone calculations, validation
// Ring 0 · no_std · Exo-OS
// ═══════════════════════════════════════════════════════════════════════════════
//
// RULE ARITH-01: checked_add/checked_sub REQUIRED for all offsets.
// Violation = silent overflow -> write at offset 0 -> superblock overwritten.
//
// Physical disk layout (4 KB blocks; LBAs in device blocks):
//   Offset   0       : Primary SuperBlock (4 KB)
//   Offset   4 KB    : EpochSlot A
//   Offset   8 KB    : EpochSlot B
//   Offset  12 KB    : Mirror SuperBlock
//   LBA  64..192     : Object Catalog Copy A (normal volume; 64..128 on small volume <= 769 LBAs)
//   LBA 192..320     : Object Catalog Copy B (normal volume; 128..192 on small volume <= 769 LBAs)
//   Offset   1 MB    : General heap (blobs, objects; object store starts at LBA 2048/769/192)
//   Offset size-8KB  : EpochSlot C
//   Offset size-4KB  : Final mirror SuperBlock
//
// Minimum size of a valid ExoFS volume: 2 MB (hardcoded constraint).

use crate::fs::exofs::core::{DiskOffset, ExofsError, ExofsResult};

// ─────────────────────────────────────────────────────────────────────────────
// Layout constants
// ─────────────────────────────────────────────────────────────────────────────

/// Size of an ExoFS block in bytes (4 KB).
pub const BLOCK_SIZE: u64 = 4096;

/// Offset of the primary SuperBlock (start of disk).
pub const SB_PRIMARY_OFFSET: u64 = 0;

/// Offset/size of the primary SuperBlock in bytes (alias).
pub const SUPERBLOCK_SIZE: u64 = 4096;

/// Start of the general heap (1 MB).
#[cfg(test)]
pub const HEAP_START_OFFSET: u64 = 1024 * 1024;

/// Offset of Epoch Slot A.
pub const EPOCH_SLOT_A_OFFSET: u64 = 4 * 1024; // 4 KB

/// Offset of Epoch Slot B.
pub const EPOCH_SLOT_B_OFFSET: u64 = 8 * 1024; // 8 KB

/// Offset of the mirror SuperBlock at 12 KB.
pub const SB_MIRROR_12K_OFFSET: u64 = 12 * 1024; // 12 KB

/// Offset from disk end for Epoch Slot C (8 KB from end).
pub const EPOCH_SLOT_C_FROM_END: u64 = 8 * 1024; // 8 KB from end

/// Offset from disk end for the final mirror SuperBlock (4 KB from end).
pub const SB_MIRROR_END_FROM_END: u64 = 4 * 1024; // 4 KB from end

/// Size of an Epoch Slot in bytes (4 KB).
pub const EPOCH_SLOT_SIZE: u64 = 4096;

// ─────────────────────────────────────────────────────────────────────────────
// Static offsets (independent of disk size)
// ─────────────────────────────────────────────────────────────────────────────

/// Returns the offset of Epoch Slot A (fixed: 4 KB).
#[inline]
pub fn epoch_slot_a() -> DiskOffset {
    DiskOffset(EPOCH_SLOT_A_OFFSET)
}

/// Returns the offset of Epoch Slot B (fixed: 8 KB).
#[inline]
pub fn epoch_slot_b() -> DiskOffset {
    DiskOffset(EPOCH_SLOT_B_OFFSET)
}

// ─────────────────────────────────────────────────────────────────────────────
// Offsets dependent on disk size
// ─────────────────────────────────────────────────────────────────────────────

/// Returns the offset of Epoch Slot C (disk_size - 8 KB).
///
/// # Rule ARITH-01
/// Uses checked_sub to prevent underflow.
#[inline]
pub fn epoch_slot_c(disk_size_bytes: u64) -> ExofsResult<DiskOffset> {
    disk_size_bytes
        .checked_sub(EPOCH_SLOT_C_FROM_END)
        .ok_or(ExofsError::OffsetOverflow)
        .map(DiskOffset)
}

/// Returns the offset of the final mirror SuperBlock (disk_size - 4 KB).
///
/// # Rule ARITH-01
#[inline]
pub fn superblock_mirror_end(disk_size_bytes: u64) -> ExofsResult<DiskOffset> {
    disk_size_bytes
        .checked_sub(SB_MIRROR_END_FROM_END)
        .ok_or(ExofsError::OffsetOverflow)
        .map(DiskOffset)
}

/// Returns the first LBA beyond the heap, i.e. the LBA of epoch slot C.
/// No allocation may reach or exceed this LBA.
/// Returns `None` if the disk is too small for a slot C or `block_size` is 0.
pub fn heap_end_lba(disk_size_bytes: u64, block_size: u64) -> Option<u64> {
    if block_size == 0 {
        return None;
    }
    let slot_c_offset = epoch_slot_c(disk_size_bytes).ok()?;
    Some(slot_c_offset.0 / block_size)
}

/// Returns the 3 SuperBlock mirror offsets for a disk of the given size.
pub fn superblock_mirror_offsets(disk_size_bytes: u64) -> ExofsResult<[DiskOffset; 3]> {
    let mirror_end = superblock_mirror_end(disk_size_bytes)?;
    Ok([
        DiskOffset(SB_PRIMARY_OFFSET),
        DiskOffset(SB_MIRROR_12K_OFFSET),
        mirror_end,
    ])
}

// ─────────────────────────────────────────────────────────────────────────────
// Unit tests (cfg(test) — compiled only with `--test`)
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
use crate::fs::exofs::test_support::TestUnwrapExt;
#[cfg(test)]
mod tests {
    use crate::memory::core::align_up;
    use super::*;

    #[test]
    fn test_superblock_mirrors() {
        let disk = 32 * 1024 * 1024u64;
        let mirrors = superblock_mirror_offsets(disk).test_unwrap();
        assert_eq!(mirrors[0].0, 0);
        assert_eq!(mirrors[1].0, SB_MIRROR_12K_OFFSET);
        assert_eq!(mirrors[2].0, disk - SB_MIRROR_END_FROM_END);
    }

    #[test]
    fn test_heap_end_lba_values() {
        let disk_16_mib = 16 * 1024 * 1024u64;
        assert_eq!(heap_end_lba(disk_16_mib, 4096), Some(4094));
        assert_eq!(heap_end_lba(disk_16_mib, 512), Some(32_752));
        assert_eq!(heap_end_lba(4096, 4096), None);
        assert_eq!(heap_end_lba(disk_16_mib, 0), None);
    }
}
