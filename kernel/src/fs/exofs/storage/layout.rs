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

/// ExoFS Magic: "EXOF".
pub const EXOFS_MAGIC: u32 = 0x4558_4F46;

/// Size of an ExoFS block in bytes (4 KB).
pub const BLOCK_SIZE: u64 = 4096;

/// Offset of the primary SuperBlock (start of disk).
pub const SB_PRIMARY_OFFSET: u64 = 0;

/// Offset/size of the primary SuperBlock in bytes (alias).
pub const SUPERBLOCK_SIZE: u64 = 4096;

/// Offset of Epoch Slot A.
pub const EPOCH_SLOT_A_OFFSET: u64 = 4 * 1024; // 4 KB

/// Offset of Epoch Slot B.
pub const EPOCH_SLOT_B_OFFSET: u64 = 8 * 1024; // 8 KB

/// Offset of the mirror SuperBlock at 12 KB.
pub const SB_MIRROR_12K_OFFSET: u64 = 12 * 1024; // 12 KB

/// Start of the general heap (1 MB).
pub const HEAP_START_OFFSET: u64 = 1024 * 1024; // 1 MB

/// Offset from disk end for Epoch Slot C (8 KB from end).
pub const EPOCH_SLOT_C_FROM_END: u64 = 8 * 1024; // 8 KB from end

/// Offset from disk end for the final mirror SuperBlock (4 KB from end).
pub const SB_MIRROR_END_FROM_END: u64 = 4 * 1024; // 4 KB from end

/// Size of an Epoch Slot in bytes (4 KB).
pub const EPOCH_SLOT_SIZE: u64 = 4096;

/// Minimum size of a valid ExoFS volume.
pub const MIN_DISK_SIZE: u64 = 2 * 1024 * 1024; // 2 MB

/// Number of superblock mirrors (primary + 12KB + end).
pub const SB_MIRROR_COUNT: usize = 3;

/// Alignment of heap allocations (4 KB blocks).
pub const HEAP_ALLOC_ALIGN: u64 = BLOCK_SIZE;

/// Number of buddy orders (2^0 * BLOCK_SIZE .. 2^MAX_BUDDY_ORDER * BLOCK_SIZE).
pub const MAX_BUDDY_ORDER: u32 = 14; // 2^14 * 4KB = 64 MB max

/// Maximum size of an allocated extent.
pub const MAX_EXTENT_SIZE: u64 = BLOCK_SIZE << MAX_BUDDY_ORDER; // 64 MB

// ─────────────────────────────────────────────────────────────────────────────
// DiskZone — description of a disk range
// ─────────────────────────────────────────────────────────────────────────────

/// Represents a contiguous region on disk.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct DiskZone {
    /// Start offset (inclusive).
    pub start: DiskOffset,
    /// Length in bytes.
    pub len: u64,
}

impl DiskZone {
    /// Checked constructor.
    ///
    /// RULE ARITH-01: `end` computation via checked_add.
    pub fn new(start: DiskOffset, len: u64) -> ExofsResult<Self> {
        if len == 0 {
            return Err(ExofsError::InvalidArgument);
        }
        // Check that start + len does not overflow.
        start.0.checked_add(len).ok_or(ExofsError::OffsetOverflow)?;
        Ok(Self { start, len })
    }

    /// End offset (exclusive).
    ///
    /// RULE ARITH-01: checked_add.
    #[inline]
    pub fn end(&self) -> ExofsResult<DiskOffset> {
        self.start
            .0
            .checked_add(self.len)
            .ok_or(ExofsError::OffsetOverflow)
            .map(DiskOffset)
    }

    /// Checks whether an offset falls within this zone.
    #[inline]
    pub fn contains(&self, offset: DiskOffset) -> bool {
        offset.0 >= self.start.0 && offset.0 < self.start.0.saturating_add(self.len)
    }

    /// Checks whether two zones overlap.
    pub fn overlaps(&self, other: &DiskZone) -> bool {
        let self_end = self.start.0.saturating_add(self.len);
        let other_end = other.start.0.saturating_add(other.len);
        self.start.0 < other_end && other.start.0 < self_end
    }

    /// Number of 4 KB blocks covered by this zone (rounded up).
    pub fn blocks_4k(&self) -> u64 {
        self.len.saturating_add(BLOCK_SIZE - 1) / BLOCK_SIZE
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Static offsets (independent of disk size)
// ─────────────────────────────────────────────────────────────────────────────

/// Returns the offset of the primary SuperBlock.
#[inline]
pub fn superblock_primary() -> DiskOffset {
    DiskOffset(SB_PRIMARY_OFFSET)
}

/// Returns the zone of the primary SuperBlock.
#[inline]
pub fn superblock_primary_zone() -> DiskZone {
    DiskZone {
        start: DiskOffset(SB_PRIMARY_OFFSET),
        len: SUPERBLOCK_SIZE,
    }
}

/// Returns the offset of Epoch Slot A (fixed: 4 KB).
#[inline]
pub fn epoch_slot_a() -> DiskOffset {
    DiskOffset(EPOCH_SLOT_A_OFFSET)
}

/// Returns the zone of Epoch Slot A.
#[inline]
pub fn epoch_slot_a_zone() -> DiskZone {
    DiskZone {
        start: DiskOffset(EPOCH_SLOT_A_OFFSET),
        len: EPOCH_SLOT_SIZE,
    }
}

/// Returns the offset of Epoch Slot B (fixed: 8 KB).
#[inline]
pub fn epoch_slot_b() -> DiskOffset {
    DiskOffset(EPOCH_SLOT_B_OFFSET)
}

/// Returns the zone of Epoch Slot B.
#[inline]
pub fn epoch_slot_b_zone() -> DiskZone {
    DiskZone {
        start: DiskOffset(EPOCH_SLOT_B_OFFSET),
        len: EPOCH_SLOT_SIZE,
    }
}

/// Returns the offset of the mirror SuperBlock at 12 KB.
#[inline]
pub fn superblock_mirror_12k() -> DiskOffset {
    DiskOffset(SB_MIRROR_12K_OFFSET)
}

/// Returns the zone of the mirror SuperBlock at 12 KB.
#[inline]
pub fn superblock_mirror_12k_zone() -> DiskZone {
    DiskZone {
        start: DiskOffset(SB_MIRROR_12K_OFFSET),
        len: SUPERBLOCK_SIZE,
    }
}

/// Returns the start offset of the general heap (1 MB).
#[inline]
pub fn heap_start() -> DiskOffset {
    DiskOffset(HEAP_START_OFFSET)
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

/// Returns the zone of Epoch Slot C.
pub fn epoch_slot_c_zone(disk_size_bytes: u64) -> ExofsResult<DiskZone> {
    let start = epoch_slot_c(disk_size_bytes)?;
    Ok(DiskZone {
        start,
        len: EPOCH_SLOT_SIZE,
    })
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

/// Returns the zone of the final mirror SuperBlock.
pub fn superblock_mirror_end_zone(disk_size_bytes: u64) -> ExofsResult<DiskZone> {
    let start = superblock_mirror_end(disk_size_bytes)?;
    Ok(DiskZone {
        start,
        len: SUPERBLOCK_SIZE,
    })
}

/// Returns the heap zone [HEAP_START, epoch_slot_c).
pub fn heap_zone(disk_size_bytes: u64) -> ExofsResult<DiskZone> {
    let start = heap_start();
    let end = epoch_slot_c(disk_size_bytes)?;
    if end.0 <= start.0 {
        return Err(ExofsError::OffsetOverflow);
    }
    let len = end.0 - start.0;
    Ok(DiskZone { start, len })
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
// Sector / byte / block conversions
// ─────────────────────────────────────────────────────────────────────────────

/// Converts an offset into a 512-byte sector number (rounded down).
#[inline]
pub fn offset_to_sector_512(offset: DiskOffset) -> u64 {
    offset.0 / 512
}

/// Converts a 512-byte sector number into an offset.
#[inline]
pub fn sector_512_to_offset(sector: u64) -> ExofsResult<DiskOffset> {
    sector
        .checked_mul(512)
        .ok_or(ExofsError::OffsetOverflow)
        .map(DiskOffset)
}

/// Converts an offset into a 4 KB block number (rounded down).
#[inline]
pub fn offset_to_block_4k(offset: DiskOffset) -> u64 {
    offset.0 / BLOCK_SIZE
}

/// Converts a 4 KB block number into an offset.
#[inline]
pub fn block_4k_to_offset(block: u64) -> ExofsResult<DiskOffset> {
    block
        .checked_mul(BLOCK_SIZE)
        .ok_or(ExofsError::OffsetOverflow)
        .map(DiskOffset)
}

/// Computes the end offset of a {start, len} zone with overflow check.
///
/// # Rule ARITH-01
#[inline]
pub fn zone_end(start: DiskOffset, len: u64) -> ExofsResult<DiskOffset> {
    start
        .0
        .checked_add(len)
        .ok_or(ExofsError::OffsetOverflow)
        .map(DiskOffset)
}

/// Verifies that {offset, len} fits within a disk of `disk_size` bytes.
///
/// # Rule ARITH-01
pub fn check_bounds(offset: DiskOffset, len: u64, disk_size: u64) -> ExofsResult<()> {
    let end = offset
        .0
        .checked_add(len)
        .ok_or(ExofsError::OffsetOverflow)?;
    if end > disk_size {
        return Err(ExofsError::OffsetOverflow);
    }
    Ok(())
}

/// Computes the offset `n` blocks after a base offset.
///
/// # Rule ARITH-01
#[inline]
pub fn blocks_to_offset(base: DiskOffset, n_blocks: u64) -> ExofsResult<DiskOffset> {
    n_blocks
        .checked_mul(BLOCK_SIZE)
        .and_then(|delta| base.0.checked_add(delta))
        .ok_or(ExofsError::OffsetOverflow)
        .map(DiskOffset)
}

/// Aligns an offset up to `align` (must be a power of 2).
///
/// # Rule ARITH-01
#[inline]
pub fn align_up(offset: DiskOffset, align: u64) -> ExofsResult<DiskOffset> {
    debug_assert!(align.is_power_of_two(), "align must be power of 2");
    let mask = align.checked_sub(1).ok_or(ExofsError::OffsetOverflow)?;
    let aligned = offset
        .0
        .checked_add(mask)
        .ok_or(ExofsError::OffsetOverflow)?
        & !mask;
    Ok(DiskOffset(aligned))
}

/// Aligns an offset down to `align`.
#[inline]
pub fn align_down(offset: DiskOffset, align: u64) -> ExofsResult<DiskOffset> {
    debug_assert!(align.is_power_of_two(), "align must be power of 2");
    let mask = align.checked_sub(1).ok_or(ExofsError::OffsetOverflow)?;
    Ok(DiskOffset(offset.0 & !mask))
}

/// Rounds `size` up to the next multiple of BLOCK_SIZE (4 KB).
///
/// # Rule ARITH-01: checked_add.
#[inline]
pub fn round_up_block_size(size: u64) -> ExofsResult<u64> {
    let mask = BLOCK_SIZE
        .checked_sub(1)
        .ok_or(ExofsError::OffsetOverflow)?;
    size.checked_add(mask)
        .ok_or(ExofsError::OffsetOverflow)
        .map(|v| v & !mask)
}

/// Number of 4 KB blocks needed to hold `size` bytes.
#[inline]
pub fn blocks_for_bytes(size: u64) -> ExofsResult<u64> {
    round_up_block_size(size).map(|rounded| rounded / BLOCK_SIZE)
}

// ─────────────────────────────────────────────────────────────────────────────
// Layout validation
// ─────────────────────────────────────────────────────────────────────────────

/// Validates that a volume of `disk_size_bytes` has a consistent ExoFS layout.
///
/// Verifies:
/// - Minimum size (2 MB)
/// - Metadata zones do not overlap
/// - Heap is at least 1 block
pub fn validate_disk_layout(disk_size_bytes: u64) -> ExofsResult<()> {
    // Minimum size.
    if disk_size_bytes < MIN_DISK_SIZE {
        return Err(ExofsError::InvalidArgument);
    }

    // Final mirror end offset must be <= disk_size.
    let mirror_end_off = superblock_mirror_end(disk_size_bytes)?;
    let mirror_end = mirror_end_off
        .0
        .checked_add(SUPERBLOCK_SIZE)
        .ok_or(ExofsError::OffsetOverflow)?;
    if mirror_end > disk_size_bytes {
        return Err(ExofsError::OffsetOverflow);
    }

    // Epoch Slot C must come before the final mirror SuperBlock.
    let slot_c = epoch_slot_c(disk_size_bytes)?;
    if slot_c.0 >= mirror_end_off.0 {
        return Err(ExofsError::OffsetOverflow);
    }

    // Heap must have at least 1 block.
    let hz = heap_zone(disk_size_bytes)?;
    if hz.len < BLOCK_SIZE {
        return Err(ExofsError::InvalidArgument);
    }

    // Heap must not overlap initial metadata.
    let meta_end = SB_MIRROR_12K_OFFSET
        .checked_add(SUPERBLOCK_SIZE)
        .ok_or(ExofsError::OffsetOverflow)?;
    if hz.start.0 < meta_end {
        return Err(ExofsError::OffsetOverflow);
    }

    Ok(())
}

/// Returns the number of 4 KB blocks available in the heap.
pub fn heap_blocks(disk_size_bytes: u64) -> ExofsResult<u64> {
    heap_zone(disk_size_bytes).and_then(|z| blocks_for_bytes(z.len))
}

// ─────────────────────────────────────────────────────────────────────────────
// LayoutMap — layout summary for a given volume
// ─────────────────────────────────────────────────────────────────────────────

/// Summary computed once when mounting the volume.
#[derive(Copy, Clone, Debug)]
pub struct LayoutMap {
    pub disk_size: u64,
    pub sb_primary: DiskOffset,
    pub epoch_slot_a: DiskOffset,
    pub epoch_slot_b: DiskOffset,
    pub sb_mirror_12k: DiskOffset,
    pub heap_start: DiskOffset,
    pub heap_end: DiskOffset,
    pub heap_len: u64,
    pub epoch_slot_c: DiskOffset,
    pub sb_mirror_end: DiskOffset,
    pub heap_blocks: u64,
}

impl LayoutMap {
    /// Builds the LayoutMap from the disk size.
    ///
    /// Returns an error if the layout is invalid.
    pub fn new(disk_size_bytes: u64) -> ExofsResult<Self> {
        validate_disk_layout(disk_size_bytes)?;

        let slot_c = epoch_slot_c(disk_size_bytes)?;
        let sb_end = superblock_mirror_end(disk_size_bytes)?;
        let hz = heap_zone(disk_size_bytes)?;
        let hb = blocks_for_bytes(hz.len)?;

        Ok(Self {
            disk_size: disk_size_bytes,
            sb_primary: DiskOffset(SB_PRIMARY_OFFSET),
            epoch_slot_a: DiskOffset(EPOCH_SLOT_A_OFFSET),
            epoch_slot_b: DiskOffset(EPOCH_SLOT_B_OFFSET),
            sb_mirror_12k: DiskOffset(SB_MIRROR_12K_OFFSET),
            heap_start: hz.start,
            heap_end: DiskOffset(hz.start.0.saturating_add(hz.len)),
            heap_len: hz.len,
            epoch_slot_c: slot_c,
            sb_mirror_end: sb_end,
            heap_blocks: hb,
        })
    }

    /// The 3 SuperBlock mirror offsets.
    pub fn superblock_mirrors(&self) -> [DiskOffset; 3] {
        [self.sb_primary, self.sb_mirror_12k, self.sb_mirror_end]
    }

    /// Returns the percentage of metadata space relative to total size.
    pub fn metadata_overhead_pct(&self) -> u64 {
        let meta = HEAP_START_OFFSET; // everything before the heap
        if self.disk_size == 0 {
            return 0;
        }
        (meta as u128 * 100 / self.disk_size as u128) as u64
    }

    /// Checks whether an offset is in the heap region.
    #[inline]
    pub fn is_in_heap(&self, offset: DiskOffset) -> bool {
        offset.0 >= self.heap_start.0 && offset.0 < self.heap_end.0
    }

    /// Checks whether a {offset, len} zone is completely within the heap.
    pub fn zone_in_heap(&self, offset: DiskOffset, len: u64) -> bool {
        let end = match offset.0.checked_add(len) {
            Some(e) => e,
            None => return false,
        };
        offset.0 >= self.heap_start.0 && end <= self.heap_end.0
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Unit tests (cfg(test) — compiled only with `--test`)
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
use crate::fs::exofs::test_support::TestUnwrapExt;
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_layout_2mb_valid() {
        assert!(validate_disk_layout(2 * 1024 * 1024).is_ok());
    }

    #[test]
    fn test_layout_too_small() {
        assert!(validate_disk_layout(1024).is_err());
    }

    #[test]
    fn test_heap_zone() {
        let disk = 64 * 1024 * 1024u64;
        let hz = heap_zone(disk).test_unwrap();
        assert_eq!(hz.start.0, HEAP_START_OFFSET);
        // The end must be at disk - 8 KB (epoch_slot_c).
        assert_eq!(hz.start.0 + hz.len, disk - EPOCH_SLOT_C_FROM_END);
    }

    #[test]
    fn test_align_up_4k() {
        let off = align_up(DiskOffset(4097), 4096).test_unwrap();
        assert_eq!(off.0, 8192);
    }

    #[test]
    fn test_round_up_block_size() {
        assert_eq!(round_up_block_size(1).test_unwrap(), 4096);
        assert_eq!(round_up_block_size(4096).test_unwrap(), 4096);
        assert_eq!(round_up_block_size(4097).test_unwrap(), 8192);
    }

    #[test]
    fn test_layout_map_new() {
        let lm = LayoutMap::new(64 * 1024 * 1024).test_unwrap();
        assert!(lm.heap_blocks > 0);
        assert!(lm.is_in_heap(DiskOffset(HEAP_START_OFFSET)));
        assert!(!lm.is_in_heap(DiskOffset(0)));
    }

    #[test]
    fn test_zone_overlaps() {
        let z1 = DiskZone::new(DiskOffset(0), 4096).test_unwrap();
        let z2 = DiskZone::new(DiskOffset(2048), 4096).test_unwrap();
        let z3 = DiskZone::new(DiskOffset(8192), 4096).test_unwrap();
        assert!(z1.overlaps(&z2));
        assert!(!z1.overlaps(&z3));
    }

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
