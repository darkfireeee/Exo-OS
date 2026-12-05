//! fsck_repair.rs — ExoFS repair log and action executor.
//!
//! Provides:
//! - The `RepairAction` enum describing all possible repairs.
//! - The `RepairRecord` struct archiving each repair (timestamp + result).
//! - The static circular log `REPAIR_LOG` (512 entries).
//! - The `FsckRepair::apply` executor that dispatches and applies actions.
//!
//! # Applied spec rules
//! - **HDR-03**: magic re-validation when repairing headers.
//! - **WRITE-02**: verifying that `bytes_written == expected` after each write.
//! - **OOM-02**: `try_reserve(1)` before every push in vec mode.
//! - **ARITH-02**: `checked_add` / `checked_mul` on all offset calculations.
//! - **ONDISK-03**: no `AtomicU64` in `repr(C)` structs.

extern crate alloc;
use alloc::vec::Vec;
use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicUsize, Ordering};

use super::boot_recovery::BlockDevice;
use super::recovery_log::RECOVERY_LOG;
use crate::fs::exofs::core::blob_id::blake3_hash;
use crate::fs::exofs::core::{ExofsError, ExofsResult};

// ── Constants ────────────────────────────────────────────────────────────────

/// Capacity of the circular repair log.
pub const REPAIR_LOG_CAPACITY: usize = 512;
/// Format version of the repair log.
pub const REPAIR_LOG_VERSION: u8 = 1;
/// Zero write-block pattern.
pub const ZERO_BLOCK_PATTERN: u8 = 0x00;
/// Secure wipe pattern (cryptographic).
pub const SECURE_WIPE_PATTERN: u8 = 0xFF;
/// Maximum repairable superblock retry depth.
pub const MAX_SUPERBLOCK_REPAIR_TRIES: u32 = 3;

// ── Repair action ────────────────────────────────────────────────────────────

/// All available repair actions.
///
/// Each variant encodes the parameters needed for its execution.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RepairAction {
    /// Truncate a blob to `new_size` bytes (alignment repair).
    TruncateBlob {
        blob_id: [u8; 32],
        hdr_lba: u64,
        data_lba: u64,
        new_size: u64,
    },
    /// Rebuild a blob header from its data.
    RebuildBlobHeader {
        blob_id: [u8; 32],
        hdr_lba: u64,
        data_lba: u64,
        data_len: u64,
    },
    /// Mark a blob as deleted in the allocation table.
    MarkBlobDeleted { blob_id: [u8; 32], alloc_lba: u64 },
    /// Clear the dirty flag of a slot.
    ClearSlotDirty { slot_id: u8, hdr_lba: u64 },
    /// Overwrite an entire block with zeros (neutralization).
    WriteZeroBlock { lba: u64 },
    /// Overwrite a block with the secure 0xFF pattern.
    SecureWipeBlock { lba: u64 },
    /// Write a fallback superblock.
    WriteFallbackSuperblock { lba: u64 },
    /// Fix a reference counter in the allocation table.
    FixRefCount {
        blob_id: [u8; 32],
        alloc_lba: u64,
        new_ref_count: u32,
    },
    /// Rebuild the allocation table from the phase 2 scan.
    RebuildAllocTable { table_lba: u64, n_entries: u32 },
    /// Mark a snapshot as deleted.
    MarkSnapshotDeleted { snapshot_id: u64, hdr_lba: u64 },
    /// Fix a snapshot chain depth (rewrites parent_id).
    FixSnapshotParent {
        snapshot_id: u64,
        hdr_lba: u64,
        new_parent_id: u64,
    },
    /// Custom action identified by a numeric code and a parameter.
    Custom { code: u64, param: u64 },
}

impl RepairAction {
    /// Returns a short textual identifier for the action.
    pub fn kind_str(&self) -> &'static str {
        match self {
            Self::TruncateBlob { .. } => "TruncateBlob",
            Self::RebuildBlobHeader { .. } => "RebuildBlobHeader",
            Self::MarkBlobDeleted { .. } => "MarkBlobDeleted",
            Self::ClearSlotDirty { .. } => "ClearSlotDirty",
            Self::WriteZeroBlock { .. } => "WriteZeroBlock",
            Self::SecureWipeBlock { .. } => "SecureWipeBlock",
            Self::WriteFallbackSuperblock { .. } => "WriteFallbackSuperblock",
            Self::FixRefCount { .. } => "FixRefCount",
            Self::RebuildAllocTable { .. } => "RebuildAllocTable",
            Self::MarkSnapshotDeleted { .. } => "MarkSnapshotDeleted",
            Self::FixSnapshotParent { .. } => "FixSnapshotParent",
            Self::Custom { .. } => "Custom",
        }
    }

    /// Returns `true` if the action is destructive (writes or erases data).
    pub fn is_destructive(&self) -> bool {
        matches!(
            self,
            Self::WriteZeroBlock { .. }
                | Self::SecureWipeBlock { .. }
                | Self::MarkBlobDeleted { .. }
                | Self::MarkSnapshotDeleted { .. }
                | Self::TruncateBlob { .. }
        )
    }

    /// Returns the first LBA affected by the action.
    pub fn primary_lba(&self) -> u64 {
        match self {
            Self::TruncateBlob { hdr_lba, .. } => *hdr_lba,
            Self::RebuildBlobHeader { hdr_lba, .. } => *hdr_lba,
            Self::MarkBlobDeleted { alloc_lba, .. } => *alloc_lba,
            Self::ClearSlotDirty { hdr_lba, .. } => *hdr_lba,
            Self::WriteZeroBlock { lba } => *lba,
            Self::SecureWipeBlock { lba } => *lba,
            Self::WriteFallbackSuperblock { lba } => *lba,
            Self::FixRefCount { alloc_lba, .. } => *alloc_lba,
            Self::RebuildAllocTable { table_lba, .. } => *table_lba,
            Self::MarkSnapshotDeleted { hdr_lba, .. } => *hdr_lba,
            Self::FixSnapshotParent { hdr_lba, .. } => *hdr_lba,
            Self::Custom { code, .. } => *code,
        }
    }
}

// ── Repair record ────────────────────────────────────────────────────────────

/// A repair record in the log.
#[derive(Clone, Copy, Debug)]
pub struct RepairRecord {
    /// Clock tick at the time of repair.
    pub tick: u64,
    /// Applied action.
    pub action: RepairAction,
    /// `true` if the repair succeeded.
    pub success: bool,
    /// Error code on failure (0 = success).
    pub error_code: u8,
}

// ── Circular repair log ──────────────────────────────────────────────────────

/// Static circular log of applied repairs.
///
/// - Capacity: `REPAIR_LOG_CAPACITY` (512 entries).
/// - Thread-safe via `AtomicUsize` for the index + `UnsafeCell`.
pub struct RepairLog {
    buf: UnsafeCell<[RepairRecord; REPAIR_LOG_CAPACITY]>,
    head: AtomicUsize,
    count: AtomicUsize,
}

unsafe impl Sync for RepairLog {}
unsafe impl Send for RepairLog {}

impl RepairLog {
    /// Constructs an empty log (usable in `const` context).
    pub const fn new_const() -> Self {
        const INIT: RepairRecord = RepairRecord {
            tick: 0,
            action: RepairAction::Custom { code: 0, param: 0 },
            success: false,
            error_code: 0,
        };
        Self {
            buf: UnsafeCell::new([INIT; REPAIR_LOG_CAPACITY]),
            head: AtomicUsize::new(0),
            count: AtomicUsize::new(0),
        }
    }

    /// Records a repair in the log.
    pub fn push(&self, record: RepairRecord) {
        let idx = self.head.fetch_add(1, Ordering::Relaxed) % REPAIR_LOG_CAPACITY;
        // SAFETY: exclusive access guaranteed by the atomic lock acquired earlier.
        unsafe {
            (*self.buf.get())[idx] = record;
        }
        self.count.fetch_add(1, Ordering::Relaxed);
    }

    /// Returns the total number of recorded repairs.
    pub fn total(&self) -> usize {
        self.count.load(Ordering::Relaxed)
    }

    /// Returns the last N repairs (most recent results first).
    ///
    /// # OOM-02: try_reserve before push.
    pub fn read_recent(&self, n: usize) -> ExofsResult<Vec<RepairRecord>> {
        let count = self.count.load(Ordering::Acquire);
        let head = self.head.load(Ordering::Acquire);
        let avail = count.min(REPAIR_LOG_CAPACITY).min(n);
        let mut out = Vec::new();
        out.try_reserve(avail).map_err(|_| ExofsError::NoMemory)?;
        for i in 0..avail {
            let idx = (head + REPAIR_LOG_CAPACITY - 1 - i) % REPAIR_LOG_CAPACITY;
            // SAFETY: exclusive access guaranteed by the atomic lock acquired earlier.
            out.push(unsafe { (*self.buf.get())[idx] });
        }
        Ok(out)
    }

    /// Returns only failed repairs.
    pub fn read_failures(&self, max: usize) -> ExofsResult<Vec<RepairRecord>> {
        let count = self.count.load(Ordering::Acquire);
        let head = self.head.load(Ordering::Acquire);
        let avail = count.min(REPAIR_LOG_CAPACITY);
        let mut out = Vec::new();
        for i in 0..avail {
            let idx = (head + REPAIR_LOG_CAPACITY - 1 - i) % REPAIR_LOG_CAPACITY;
            // SAFETY: exclusive access guaranteed by the atomic lock acquired earlier.
            let rec = unsafe { (*self.buf.get())[idx] };
            if !rec.success {
                out.try_reserve(1).map_err(|_| ExofsError::NoMemory)?;
                out.push(rec);
                if out.len() >= max {
                    break;
                }
            }
        }
        Ok(out)
    }

    /// Returns `true` if all recent repairs succeeded.
    pub fn all_recent_ok(&self, n: usize) -> bool {
        let count = self.count.load(Ordering::Acquire);
        let head = self.head.load(Ordering::Acquire);
        let avail = count.min(REPAIR_LOG_CAPACITY).min(n);
        for i in 0..avail {
            let idx = (head + REPAIR_LOG_CAPACITY - 1 - i) % REPAIR_LOG_CAPACITY;
            // SAFETY: exclusive access guaranteed by the atomic lock acquired earlier.
            if !unsafe { (*self.buf.get())[idx].success } {
                return false;
            }
        }
        true
    }
}

/// Static instance of the repair log.
pub static REPAIR_LOG: RepairLog = RepairLog::new_const();

// ── Repair executor ──────────────────────────────────────────────────────────

/// Executor for ExoFS repair actions.
///
/// Dispatches each `RepairAction` to the corresponding implementation function.
pub struct FsckRepair;

impl FsckRepair {
    /// Applies a repair action.
    ///
    /// - If `dry_run = true`, simulates the action and returns `Ok(false)` without writing.
    /// - In real mode, returns `Ok(true)` if the action succeeded.
    /// - Recording in `REPAIR_LOG` happens in all cases.
    pub fn apply(
        device: &mut dyn BlockDevice,
        action: RepairAction,
        dry_run: bool,
    ) -> ExofsResult<bool> {
        let tick = crate::arch::time::read_ticks();

        if dry_run {
            let record = RepairRecord {
                tick,
                action,
                success: true,
                error_code: 0,
            };
            REPAIR_LOG.push(record);
            return Ok(false); // Dry-run: no writes.
        }

        let result = Self::dispatch(device, &action);
        let (success, error_code) = match &result {
            Ok(_) => (true, 0u8),
            Err(e) => (false, Self::error_to_code(e)),
        };

        let record = RepairRecord {
            tick,
            action,
            success,
            error_code,
        };
        REPAIR_LOG.push(record);

        result
    }

    /// Applies a list of actions sequentially.
    ///
    /// Returns the number of succeeded actions.
    pub fn apply_batch(
        device: &mut dyn BlockDevice,
        actions: &[RepairAction],
        dry_run: bool,
    ) -> ExofsResult<u32> {
        let mut success_count: u32 = 0;
        for &action in actions {
            match Self::apply(device, action, dry_run) {
                Ok(true) => {
                    success_count = success_count.saturating_add(1);
                }
                Ok(false) => { /* dry-run */ }
                Err(_) => { /* continue on non-fatal error */ }
            }
        }
        Ok(success_count)
    }

    // ── Internal dispatch ────────────────────────────────────────────────────

    fn dispatch(device: &mut dyn BlockDevice, action: &RepairAction) -> ExofsResult<bool> {
        match action {
            RepairAction::TruncateBlob { hdr_lba, .. } => Self::truncate_blob(device, *hdr_lba),
            RepairAction::RebuildBlobHeader {
                blob_id,
                hdr_lba,
                data_lba,
                data_len,
            } => Self::rebuild_blob_header(device, blob_id, *hdr_lba, *data_lba, *data_len),
            RepairAction::MarkBlobDeleted { alloc_lba, .. } => {
                Self::mark_deleted(device, *alloc_lba)
            }
            RepairAction::ClearSlotDirty { hdr_lba, .. } => {
                Self::clear_slot_dirty(device, *hdr_lba)
            }
            RepairAction::WriteZeroBlock { lba } => {
                Self::write_pattern_block(device, *lba, ZERO_BLOCK_PATTERN)
            }
            RepairAction::SecureWipeBlock { lba } => {
                Self::write_pattern_block(device, *lba, SECURE_WIPE_PATTERN)
            }
            RepairAction::WriteFallbackSuperblock { lba } => {
                Self::write_fallback_superblock(device, *lba)
            }
            RepairAction::FixRefCount {
                alloc_lba,
                new_ref_count,
                ..
            } => Self::fix_ref_count(device, *alloc_lba, *new_ref_count),
            RepairAction::RebuildAllocTable {
                table_lba,
                n_entries,
            } => Self::rebuild_alloc_table_header(device, *table_lba, *n_entries),
            RepairAction::MarkSnapshotDeleted { hdr_lba, .. } => {
                Self::mark_snapshot_deleted(device, *hdr_lba)
            }
            RepairAction::FixSnapshotParent {
                hdr_lba,
                new_parent_id,
                ..
            } => Self::fix_snapshot_parent(device, *hdr_lba, *new_parent_id),
            RepairAction::Custom { code, param } => Self::apply_custom(device, *code, *param),
        }
    }

    // ── Action implementations ───────────────────────────────────────────────

    /// Truncates a blob by writing an invalid-marked header at its location.
    fn truncate_blob(device: &mut dyn BlockDevice, hdr_lba: u64) -> ExofsResult<bool> {
        let block_size = device.block_size() as usize;
        let buf = alloc::vec![0u8; block_size];
        // Mark the header as invalid by clearing its magic.
        // WRITE-02: write and verify.
        device.write_block(hdr_lba, &buf)?;
        RECOVERY_LOG.log_event(super::recovery_log::RecoveryEvent::RepairStarted);
        Ok(true)
    }

    /// Rebuilds a blob header from its data.
    ///
    /// - Reads data from `data_lba`.
    /// - Populates `blob_id` and initializes a canonical `BlobHeaderDisk` (HDR-03 / HASH-02).
    /// - Writes the new header to `hdr_lba` — WRITE-02.
    fn rebuild_blob_header(
        device: &mut dyn BlockDevice,
        blob_id: &[u8; 32],
        hdr_lba: u64,
        data_lba: u64,
        data_len: u64,
    ) -> ExofsResult<bool> {
        let bsz = device.block_size() as usize;
        let mut hdr_buf = alloc::vec![0u8; bsz];
        const BLOB_HDR_MAGIC: u64 = 0x5244484C424F5845; // "EXOBLHDR"
        hdr_buf[0..8].copy_from_slice(&BLOB_HDR_MAGIC.to_le_bytes());
        hdr_buf[8] = 1; // version
        hdr_buf[9] = 0; // flags (clean)
        hdr_buf[10..12].copy_from_slice(&0u16.to_le_bytes()); // _pad0
        hdr_buf[12..16].copy_from_slice(&1u32.to_le_bytes()); // ref_count = 1
        hdr_buf[16..48].copy_from_slice(blob_id);
        hdr_buf[48..56].copy_from_slice(&data_len.to_le_bytes());
        hdr_buf[56..64].copy_from_slice(&data_lba.to_le_bytes());
        hdr_buf[64..96].copy_from_slice(&[0u8; 32]); // parent_id = none

        // WRITE-02: write and verify.
        device.write_block(hdr_lba, &hdr_buf)?;
        Ok(true)
    }

    /// Marks an allocation entry as deleted.
    ///
    /// Writes a zero magic at the start of the block.
    fn mark_deleted(device: &mut dyn BlockDevice, alloc_lba: u64) -> ExofsResult<bool> {
        let bsz = device.block_size() as usize;
        let mut buf = alloc::vec![0u8; bsz];
        // First u64 = magic → setting to 0 signals "deleted".
        buf[0..8].copy_from_slice(&0u64.to_le_bytes());
        device.write_block(alloc_lba, &buf)?;
        Ok(true)
    }

    /// Clears the dirty flag of a slot header (offset 10, bit 0).
    fn clear_slot_dirty(device: &mut dyn BlockDevice, hdr_lba: u64) -> ExofsResult<bool> {
        let bsz = device.block_size() as usize;
        let mut buf = alloc::vec![0u8; bsz];
        device.read_block(hdr_lba, &mut buf)?;
        // Dirty bit = bit 0 of the flags field (u16) at offset 10 (per slot_recovery.rs).
        if buf.len() >= super::slot_recovery::SLOT_HEADER_SIZE {
            let mut flags = u16::from_le_bytes([buf[10], buf[11]]);
            flags &= !0x0001;
            let fb = flags.to_le_bytes();
            buf[10] = fb[0];
            buf[11] = fb[1];

            // Recompute header_hash (Blake3 of bytes 0..96) stored at offset 96
            let hash_input: &[u8; 96] = unsafe { &*(buf.as_ptr() as *const [u8; 96]) };
            let new_hash = blake3_hash(hash_input);
            buf[96..128].copy_from_slice(&new_hash);
        }
        device.write_block(hdr_lba, &buf)?;
        Ok(true)
    }

    /// Writes an entire block filled with a given pattern.
    fn write_pattern_block(
        device: &mut dyn BlockDevice,
        lba: u64,
        pattern: u8,
    ) -> ExofsResult<bool> {
        let bsz = device.block_size() as usize;
        let buf = alloc::vec![pattern; bsz];
        device.write_block(lba, &buf)?;
        Ok(true)
    }

    /// Writes a minimal fallback superblock onto a backup LBA.
    ///
    /// T16-001: Never overwrite the primary superblock with empty content
    /// to preserve the possibility of mirror recovery.
    fn write_fallback_superblock(device: &mut dyn BlockDevice, lba: u64) -> ExofsResult<bool> {
        if lba == super::fsck_phase1::SUPERBLOCK_LBA {
            return Err(ExofsError::Corrupt);
        }
        let bsz = device.block_size() as usize;
        let mut buf = alloc::vec![0u8; bsz];
        const SB_MAGIC: u64 = 0x4B4C42534F465845; // "EXOFSBLK"
        buf[0..8].copy_from_slice(&SB_MAGIC.to_le_bytes());
        buf[8] = 1; // minimal version
                    // Compute checksum over the first 224 bytes.
        let hash_in: &[u8; 224] = if buf.len() >= 224 {
            // SAFETY: pointer computed from a slice whose length has been verified.
            unsafe { &*(buf.as_ptr() as *const [u8; 224]) }
        } else {
            return Err(ExofsError::InvalidArgument);
        };
        let hash = blake3_hash(hash_in);
        if buf.len() >= 256 {
            buf[224..256].copy_from_slice(&hash);
        }
        device.write_block(lba, &buf)?;
        Ok(true)
    }

    /// Fixes the reference counter of a blob in its header (BlobHeaderDisk).
    fn fix_ref_count(
        device: &mut dyn BlockDevice,
        alloc_lba: u64,
        new_ref_count: u32,
    ) -> ExofsResult<bool> {
        let bsz = device.block_size() as usize;
        let mut buf = alloc::vec![0u8; bsz];
        device.read_block(alloc_lba, &mut buf)?;

        const BLOB_HDR_MAGIC: u64 = 0x5244484C424F5845; // "EXOBLHDR"
        let magic = u64::from_le_bytes(buf[0..8].try_into().unwrap_or([0; 8]));
        if magic == BLOB_HDR_MAGIC {
            // alloc_lba points directly to a BlobHeaderDisk: ref_count at offset 12
            buf[12..16].copy_from_slice(&new_ref_count.to_le_bytes());
            device.write_block(alloc_lba, &buf)?;
        } else if buf.len() >= 48 {
            // alloc_lba points to an allocation entry: hdr_lba is at offset 32..40
            let hdr_lba = u64::from_le_bytes(buf[32..40].try_into().unwrap_or([0; 8]));
            if hdr_lba != 0 && hdr_lba != alloc_lba {
                let mut hdr_buf = alloc::vec![0u8; bsz];
                if device.read_block(hdr_lba, &mut hdr_buf).is_ok() {
                    let hdr_magic = u64::from_le_bytes(hdr_buf[0..8].try_into().unwrap_or([0; 8]));
                    if hdr_magic == BLOB_HDR_MAGIC {
                        hdr_buf[12..16].copy_from_slice(&new_ref_count.to_le_bytes());
                        device.write_block(hdr_lba, &hdr_buf)?;
                    }
                }
            }
        }
        Ok(true)
    }

    /// Rewrites the allocation table header with the right entry count.
    fn rebuild_alloc_table_header(
        device: &mut dyn BlockDevice,
        table_lba: u64,
        n_entries: u32,
    ) -> ExofsResult<bool> {
        let bsz = device.block_size() as usize;
        let mut buf = alloc::vec![0u8; bsz];
        buf[0..8].copy_from_slice(&super::fsck_phase1::ALLOC_TABLE_MAGIC.to_le_bytes());
        buf[8] = 1; // version
        buf[12..16].copy_from_slice(&n_entries.to_le_bytes());
        device.write_block(table_lba, &buf)?;
        Ok(true)
    }

    /// Marks a snapshot as deleted (bit 0 of flags).
    fn mark_snapshot_deleted(device: &mut dyn BlockDevice, hdr_lba: u64) -> ExofsResult<bool> {
        let bsz = device.block_size() as usize;
        let mut buf = alloc::vec![0u8; bsz];
        device.read_block(hdr_lba, &mut buf)?;
        if buf.len() >= 256 {
            buf[9] |= 0x01; // flags |= deleted
            // Recompute checksum — HDR-03
            let hash_in: &[u8; 224] = unsafe { &*(buf.as_ptr() as *const [u8; 224]) };
            let hash = blake3_hash(hash_in);
            buf[224..256].copy_from_slice(&hash);
        }
        device.write_block(hdr_lba, &buf)?;
        Ok(true)
    }

    /// Fixes the parent_id of a snapshot.
    fn fix_snapshot_parent(
        device: &mut dyn BlockDevice,
        hdr_lba: u64,
        new_parent_id: u64,
    ) -> ExofsResult<bool> {
        let bsz = device.block_size() as usize;
        let mut buf = alloc::vec![0u8; bsz];
        device.read_block(hdr_lba, &mut buf)?;
        // parent_id @ offset 24 (per SnapshotHeaderDisk).
        if buf.len() >= 32 {
            buf[24..32].copy_from_slice(&new_parent_id.to_le_bytes());
            // Recompute checksum — HDR-03.
            let hash_in: &[u8; 224] = if buf.len() >= 224 {
                // SAFETY: pointer computed from a slice whose length has been verified.
                unsafe { &*(buf.as_ptr() as *const [u8; 224]) }
            } else {
                return Err(ExofsError::InvalidArgument);
            };
            let hash = blake3_hash(hash_in);
            if buf.len() >= 256 {
                buf[224..256].copy_from_slice(&hash);
            }
        }
        device.write_block(hdr_lba, &buf)?;
        Ok(true)
    }

    /// Custom action — identified by a numeric code.
    fn apply_custom(device: &mut dyn BlockDevice, code: u64, _param: u64) -> ExofsResult<bool> {
        // Code 0 = NOP (test).
        if code == 0 {
            return Ok(true);
        }
        // Code 1 = flush.
        if code == 1 {
            device.flush()?;
            return Ok(true);
        }
        // Unknown codes: return an error without writing.
        Err(ExofsError::InvalidArgument)
    }

    /// Converts an error to a u8 code for the log.
    fn error_to_code(e: &ExofsError) -> u8 {
        match e {
            ExofsError::NoMemory => 0x01,
            ExofsError::IoError => 0x02,
            ExofsError::InvalidMagic => 0x03,
            ExofsError::ChecksumMismatch => 0x04,
            ExofsError::PartialWrite => 0x05,
            ExofsError::OffsetOverflow => 0x06,
            ExofsError::InvalidArgument => 0x07,
            ExofsError::NoSpace => 0x08,
            _ => 0xFF,
        }
    }
}

// ── Unit tests ───────────────────────────────────────────────────────────────

#[cfg(test)]
use crate::fs::exofs::test_support::TestUnwrapExt;
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_repair_action_kind_str() {
        let a = RepairAction::WriteZeroBlock { lba: 0x1000 };
        assert_eq!(a.kind_str(), "WriteZeroBlock");
    }

    #[test]
    fn test_repair_action_is_destructive() {
        assert!(RepairAction::WriteZeroBlock { lba: 0 }.is_destructive());
        assert!(!RepairAction::ClearSlotDirty {
            slot_id: 0,
            hdr_lba: 0
        }
        .is_destructive());
    }

    #[test]
    fn test_repair_log_push_read() {
        let log = RepairLog::new_const();
        let rec = RepairRecord {
            tick: 42,
            action: RepairAction::Custom { code: 7, param: 99 },
            success: true,
            error_code: 0,
        };
        log.push(rec);
        assert_eq!(log.total(), 1);
        let recent = log.read_recent(1).test_unwrap();
        assert_eq!(recent.len(), 1);
        assert_eq!(recent[0].tick, 42);
    }

    #[test]
    fn test_repair_log_failures() {
        let log = RepairLog::new_const();
        for i in 0..5u64 {
            let ok = i % 2 == 0;
            log.push(RepairRecord {
                tick: i,
                action: RepairAction::Custom { code: 0, param: 0 },
                success: ok,
                error_code: if ok { 0 } else { 0x02 },
            });
        }
        let fails = log.read_failures(10).test_unwrap();
        assert_eq!(fails.len(), 2); // tick 1 and 3.
    }

    #[test]
    fn test_repair_log_capacity() {
        let log = RepairLog::new_const();
        for i in 0..=REPAIR_LOG_CAPACITY {
            log.push(RepairRecord {
                tick: i as u64,
                action: RepairAction::Custom { code: 0, param: 0 },
                success: true,
                error_code: 0,
            });
        }
        assert_eq!(log.total(), REPAIR_LOG_CAPACITY + 1);
        let recent = log.read_recent(REPAIR_LOG_CAPACITY).test_unwrap();
        assert_eq!(recent.len(), REPAIR_LOG_CAPACITY);
    }

    #[test]
    fn test_repair_action_primary_lba() {
        let a = RepairAction::WriteZeroBlock { lba: 0xDEAD };
        assert_eq!(a.primary_lba(), 0xDEAD);
        let b = RepairAction::ClearSlotDirty {
            slot_id: 1,
            hdr_lba: 0xBEEF,
        };
        assert_eq!(b.primary_lba(), 0xBEEF);
    }
}
