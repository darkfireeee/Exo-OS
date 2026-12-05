//! fsck_phase1.rs — Fsck phase 1: header and superblock verification.
//!
//! Reads and validates fundamental structures:
//! - Superblock header (magic + checksum, HDR-03).
//! - Blob allocation table consistency.
//! - Validity of slot/epoch journal headers.
//!
//! # Applied spec rules
//! - **HDR-03**: magic verified FIRST on every header.
//! - **OOM-02**: `try_reserve(1)` before every `Vec::push`.
//! - **ARITH-02**: `checked_add` on offsets and counters.

extern crate alloc;
use super::boot_recovery::BlockDevice;
use super::ondisk::read_pod;
#[cfg(test)]
use super::ondisk::zero_pod;
use super::recovery_audit::RECOVERY_AUDIT;
use super::recovery_log::RECOVERY_LOG;
use crate::fs::exofs::core::blob_id::blake3_hash;
use crate::fs::exofs::core::{ExofsError, ExofsResult};
use alloc::vec::Vec;

// ── Constants ────────────────────────────────────────────────────────────────

/// Magic of the ExoFS superblock: "EXOFSBLK".
pub const SUPERBLOCK_MAGIC: u64 = 0x4B4C42534F465845; // "EXOFSBLK"

/// Current version of the superblock.
pub const SUPERBLOCK_VERSION: u8 = 1;

/// Size of the on-disk superblock.
pub const SUPERBLOCK_SIZE: usize = 256;
/// Max disk block size supported for superblock reading.
/// `read_block` writes `block_size` bytes (BlockDevice contract); the buffer must
/// therefore be at least `block_size` (512/4096) and not SUPERBLOCK_SIZE — otherwise
/// stack overflow. Cf. FIX-FSCK-OOB.
pub const SB_READ_BUF: usize = 4096;

/// Magic of the allocation table: "EXOBLKAT".
pub const ALLOC_TABLE_MAGIC: u64 = 0x54414B4C424F5845; // "EXOBLKAT"

/// Magic of the blob region header: "EXOBLREG".
pub const BLOB_REGION_MAGIC: u64 = 0x47455242_4C424F45; // "EXOBLREG"

// ── Superblock header ────────────────────────────────────────────────────────

/// On-disk header of the ExoFS superblock — `repr(C)`, 256 bytes.
///
/// # ONDISK-03
/// No `AtomicU64`.
///
/// # Layout
/// ```text
/// off   0 : magic          u64   8B
/// off   8 : version        u8    1B
/// off   9 : flags          u8    1B
/// off  10 : _pad0          u16   2B
/// off  12 : block_size     u32   4B
/// off  16 : total_blocks   u64   8B
/// off  24 : free_blocks    u64   8B
/// off  32 : epoch_id       u64   8B
/// off  40 : n_blobs        u64   8B
/// off  48 : alloc_lba      u64   8B  — allocation table LBA
/// off  56 : journal_lba    u64   8B
/// off  64 : blob_region_start u64 8B
/// off  72 : blob_region_end   u64 8B
/// off  80 : snapshot_count u32   4B
/// off  84 : _pad1          u32   4B
/// off  88 : uuid           [u8;16] 16B
/// off 104 : _reserved      [u8;120] 120B
/// off 224 : sb_hash        [u8;32] 32B — Blake3(bytes[0..224])
/// total : 256B
/// ```
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct SuperblockDisk {
    pub magic: u64,
    pub version: u8,
    pub flags: u8,
    pub _pad0: u16,
    pub block_size: u32,
    pub total_blocks: u64,
    pub free_blocks: u64,
    pub epoch_id: u64,
    pub n_blobs: u64,
    pub alloc_lba: u64,
    pub journal_lba: u64,
    pub blob_region_start: u64,
    pub blob_region_end: u64,
    pub snapshot_count: u32,
    pub _pad1: u32,
    pub uuid: [u8; 16],
    pub _reserved: [u8; 120],
    pub sb_hash: [u8; 32],
}

const _: () = assert!(
    core::mem::size_of::<SuperblockDisk>() == SUPERBLOCK_SIZE,
    "SuperblockDisk doit faire 256 octets"
);

impl SuperblockDisk {
    /// Deserializes from a 256-byte buffer with HDR-03 verification.
    ///
    /// # HDR-03 — Strict order:
    /// 1. magic == SUPERBLOCK_MAGIC
    /// 2. version == SUPERBLOCK_VERSION
    /// 3. sb_hash == Blake3(bytes[0..224])
    pub fn from_bytes(buf: &[u8; SUPERBLOCK_SIZE]) -> ExofsResult<Self> {
        // 1. Magic FIRST (HDR-03).
        let magic = u64::from_le_bytes(buf[0..8].try_into().unwrap_or([0; 8]));
        if magic != SUPERBLOCK_MAGIC {
            return Err(ExofsError::InvalidMagic);
        }

        // 2. Version.
        if buf[8] != SUPERBLOCK_VERSION {
            return Err(ExofsError::InvalidMagic);
        }

        // 3. Blake3 checksum over bytes[0..224].
        let computed = blake3_hash(buf[0..224].try_into().unwrap_or(&[0u8; 224]));
        let stored: [u8; 32] = buf[224..256].try_into().unwrap_or([0; 32]);
        if computed != stored {
            return Err(ExofsError::ChecksumMismatch);
        }

        read_pod(buf)
    }

    /// `true` if block_size is a power of 2 in the range [512, 65536].
    #[inline]
    pub fn block_size_valid(&self) -> bool {
        let bs = self.block_size;
        bs >= 512 && bs <= 65536 && bs.is_power_of_two()
    }

    /// `true` if the blob region bounds are consistent.
    #[inline]
    pub fn blob_region_valid(&self) -> bool {
        self.blob_region_end > self.blob_region_start
    }

    /// `true` if free_blocks ≤ total_blocks.
    #[inline]
    pub fn free_blocks_valid(&self) -> bool {
        self.free_blocks <= self.total_blocks
    }
}

// ── Phase 1 error ────────────────────────────────────────────────────────────

/// Anomaly type detected during phase 1.
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase1ErrorKind {
    /// Invalid superblock magic.
    SuperblockBadMagic = 0x01,
    /// Invalid superblock checksum.
    SuperblockBadChecksum = 0x02,
    /// Unsupported superblock version.
    SuperblockBadVersion = 0x03,
    /// Invalid block size.
    InvalidBlockSize = 0x04,
    /// free_blocks > total_blocks.
    FreeBlocksOverflow = 0x05,
    /// Inconsistent blob region (end ≤ start).
    InvalidBlobRegion = 0x06,
    /// Invalid allocation table magic.
    AllocTableBadMagic = 0x10,
    /// Invalid allocation table checksum.
    AllocTableBadChecksum = 0x11,
    /// Invalid blob region header magic.
    BlobRegionBadMagic = 0x20,
    /// I/O read failed.
    IoError = 0xFE,
    /// Generic anomaly.
    Generic = 0xFF,
}

/// A phase 1 error entry.
#[derive(Clone, Copy, Debug)]
pub struct Phase1Error {
    /// Anomaly type.
    pub kind: Phase1ErrorKind,
    /// Affected LBA.
    pub lba: u64,
    /// Additional details.
    pub detail: u64,
}

// ── Phase 1 report ───────────────────────────────────────────────────────────

/// Complete report for fsck phase 1.
#[derive(Clone, Debug)]
pub struct Phase1Report {
    /// Detected errors.
    pub errors: Vec<Phase1Error>,
    /// Read superblock (if valid).
    pub superblock: Option<SuperblockDisk>,
    /// `true` if the superblock is valid.
    pub superblock_ok: bool,
    /// `true` if the superblock is corrupt (inverse of `superblock_ok`).
    pub superblock_corrupt: bool,
    /// `true` if the allocation table is valid.
    pub alloc_table_ok: bool,
    /// `true` if the blob region is consistent.
    pub blob_region_ok: bool,
    /// Number of LBAs checked.
    pub lbas_checked: u64,
}

impl Phase1Report {
    /// `true` if no errors.
    #[inline]
    pub fn is_clean(&self) -> bool {
        self.errors.is_empty()
    }

    /// Number of errors.
    #[inline]
    pub fn error_count(&self) -> usize {
        self.errors.len()
    }

    /// Returns a copy of the error list (independent allocation).
    ///
    /// # OOM-02
    /// `try_reserve(n)` before pushes.
    pub fn error_summary(&self) -> ExofsResult<Vec<Phase1Error>> {
        let n = self.errors.len();
        let mut v = Vec::new();
        v.try_reserve(n).map_err(|_| ExofsError::NoMemory)?;
        for e in &self.errors {
            v.push(*e);
        }
        Ok(v)
    }
}

// ── Compatibility aliases for recovery/mod.rs ────────────────────────────────

/// Superblock LBA (alias of `FsckPhase1::DEFAULT_SUPERBLOCK_LBA`).
pub const SUPERBLOCK_LBA: u64 = 0x0800;
/// Superblock header magic (alias of `SUPERBLOCK_MAGIC`).
pub const SUPERBLOCK_HDR_MAGIC: u64 = SUPERBLOCK_MAGIC;

/// Configuration options for fsck Phase 1.
#[derive(Debug, Default, Clone, Copy)]
pub struct Phase1Options {
    /// Maximum number of errors before aborting (0 = unlimited).
    pub max_errors: usize,
    /// Verify blob checksums.
    pub verify_checksums: bool,
    /// Superblock LBA to use (0 = default = `SUPERBLOCK_LBA`).
    pub override_lba: u64,
}

// ── Phase 1 executor ─────────────────────────────────────────────────────────

/// Executor for fsck phase 1.
pub struct FsckPhase1;

impl FsckPhase1 {
    /// Default superblock LBA.
    pub const DEFAULT_SUPERBLOCK_LBA: u64 = 0x0800;

    /// Executes full phase 1.
    ///
    /// # Steps
    /// 1. Read + validate the superblock (HDR-03).
    /// 2. Validate scalar fields of the superblock.
    /// 3. Read + validate the allocation table header.
    /// 4. Read + validate the blob region header.
    ///
    /// Does not raise a fatal error on an anomaly: errors are
    /// collected in `Phase1Report.errors`.
    pub fn run(device: &dyn BlockDevice) -> ExofsResult<Phase1Report> {
        Self::run_at(device, Self::DEFAULT_SUPERBLOCK_LBA)
    }

    /// Executes phase 1 with options.
    pub fn run_with_options(
        device: &dyn BlockDevice,
        opts: &Phase1Options,
    ) -> ExofsResult<Phase1Report> {
        let lba = if opts.override_lba != 0 {
            opts.override_lba
        } else {
            Self::DEFAULT_SUPERBLOCK_LBA
        };
        Self::run_at(device, lba)
    }

    /// Executes phase 1 with a custom superblock LBA.
    pub fn run_at(device: &dyn BlockDevice, sb_lba: u64) -> ExofsResult<Phase1Report> {
        RECOVERY_LOG.log_phase_start(1);

        let mut errors: Vec<Phase1Error> = Vec::new();
        let mut superblock: Option<SuperblockDisk> = None;
        let mut alloc_table_ok = false;
        let mut blob_region_ok = false;
        let mut lbas_checked: u64 = 0;

        // ── Step 1: read superblock ────────────────────────────────────────
        // FIX-FSCK-OOB: read_block writes block_size bytes (≠ SUPERBLOCK_SIZE=256).
        // Read a FULL BLOCK into a properly sized buffer, then copy the
        // first SUPERBLOCK_SIZE bytes — otherwise stack overflow.
        let sb_blk = (device.block_size() as usize).min(SB_READ_BUF);
        let mut sb_block = [0u8; SB_READ_BUF];
        let mut sb_buf = [0u8; SUPERBLOCK_SIZE];
        let sb_read = if sb_blk < SUPERBLOCK_SIZE {
            Err(ExofsError::InvalidState)
        } else {
            device.read_block(sb_lba, &mut sb_block[..sb_blk])
        };
        match sb_read {
            Ok(()) => {
                sb_buf.copy_from_slice(&sb_block[..SUPERBLOCK_SIZE]);
            }
            Err(_) => {
                errors.try_reserve(1).map_err(|_| ExofsError::NoMemory)?;
                errors.push(Phase1Error {
                    kind: Phase1ErrorKind::IoError,
                    lba: sb_lba,
                    detail: 0,
                });
                // No superblock → stop phase 1.
                let report = Phase1Report {
                    errors,
                    superblock: None,
                    superblock_ok: false,
                    superblock_corrupt: true,
                    alloc_table_ok: false,
                    blob_region_ok: false,
                    lbas_checked: 0,
                };
                RECOVERY_LOG.log_phase_done(1, 1);
                return Ok(report);
            }
        }
        lbas_checked = lbas_checked.checked_add(1).unwrap_or(u64::MAX);

        // ── Step 2: superblock validation (HDR-03) ─────────────────────────
        match SuperblockDisk::from_bytes(&sb_buf) {
            Err(ExofsError::InvalidMagic) => {
                RECOVERY_AUDIT.record_invalid_magic(sb_lba, 0);
                errors.try_reserve(1).map_err(|_| ExofsError::NoMemory)?;
                errors.push(Phase1Error {
                    kind: Phase1ErrorKind::SuperblockBadMagic,
                    lba: sb_lba,
                    detail: 0,
                });
            }
            Err(ExofsError::ChecksumMismatch) => {
                RECOVERY_AUDIT.record_checksum_invalid(sb_lba, 0, 0);
                errors.try_reserve(1).map_err(|_| ExofsError::NoMemory)?;
                errors.push(Phase1Error {
                    kind: Phase1ErrorKind::SuperblockBadChecksum,
                    lba: sb_lba,
                    detail: 0,
                });
            }
            Err(_) => {
                errors.try_reserve(1).map_err(|_| ExofsError::NoMemory)?;
                errors.push(Phase1Error {
                    kind: Phase1ErrorKind::Generic,
                    lba: sb_lba,
                    detail: 0,
                });
            }
            Ok(sb) => {
                superblock = Some(sb);

                // ── Step 3: scalar field validation ────────────────────────
                if !sb.block_size_valid() {
                    errors.try_reserve(1).map_err(|_| ExofsError::NoMemory)?;
                    errors.push(Phase1Error {
                        kind: Phase1ErrorKind::InvalidBlockSize,
                        lba: sb_lba,
                        detail: sb.block_size as u64,
                    });
                }

                if !sb.free_blocks_valid() {
                    errors.try_reserve(1).map_err(|_| ExofsError::NoMemory)?;
                    errors.push(Phase1Error {
                        kind: Phase1ErrorKind::FreeBlocksOverflow,
                        lba: sb_lba,
                        detail: sb.free_blocks,
                    });
                }

                if !sb.blob_region_valid() {
                    errors.try_reserve(1).map_err(|_| ExofsError::NoMemory)?;
                    errors.push(Phase1Error {
                        kind: Phase1ErrorKind::InvalidBlobRegion,
                        lba: sb_lba,
                        detail: sb.blob_region_start,
                    });
                } else {
                    // ── Step 4: validate allocation table ──────────────────
                    let alloc_lba = sb.alloc_lba;
                    let mut alloc_buf = [0u8; 64];
                    let read_alloc = if sb_blk < 64 {
                        Err(ExofsError::InvalidState)
                    } else {
                        device.read_block(alloc_lba, &mut sb_block[..sb_blk])
                    };
                    if read_alloc.is_ok() {
                        alloc_buf.copy_from_slice(&sb_block[..64]);
                        lbas_checked = lbas_checked.checked_add(1).unwrap_or(u64::MAX);
                        let magic =
                            u64::from_le_bytes(alloc_buf[0..8].try_into().unwrap_or([0; 8]));
                        if magic != ALLOC_TABLE_MAGIC {
                            RECOVERY_AUDIT.record_invalid_magic(alloc_lba, magic);
                            errors.try_reserve(1).map_err(|_| ExofsError::NoMemory)?;
                            errors.push(Phase1Error {
                                kind: Phase1ErrorKind::AllocTableBadMagic,
                                lba: alloc_lba,
                                detail: magic,
                            });
                        } else {
                            alloc_table_ok = true;
                        }
                    } else {
                        errors.try_reserve(1).map_err(|_| ExofsError::NoMemory)?;
                        errors.push(Phase1Error {
                            kind: Phase1ErrorKind::IoError,
                            lba: alloc_lba,
                            detail: 0,
                        });
                    }

                    // ── Step 5: validate blob region header ────────────────
                    let region_lba = sb.blob_region_start;
                    let mut region_buf = [0u8; 64];
                    let read_region = if sb_blk < 64 {
                        Err(ExofsError::InvalidState)
                    } else {
                        device.read_block(region_lba, &mut sb_block[..sb_blk])
                    };
                    if read_region.is_ok() {
                        region_buf.copy_from_slice(&sb_block[..64]);
                        lbas_checked = lbas_checked.checked_add(1).unwrap_or(u64::MAX);
                        let magic =
                            u64::from_le_bytes(region_buf[0..8].try_into().unwrap_or([0; 8]));
                        if magic != BLOB_REGION_MAGIC {
                            RECOVERY_AUDIT.record_invalid_magic(region_lba, magic);
                            errors.try_reserve(1).map_err(|_| ExofsError::NoMemory)?;
                            errors.push(Phase1Error {
                                kind: Phase1ErrorKind::BlobRegionBadMagic,
                                lba: region_lba,
                                detail: magic,
                            });
                        } else {
                            blob_region_ok = true;
                        }
                    } else {
                        errors.try_reserve(1).map_err(|_| ExofsError::NoMemory)?;
                        errors.push(Phase1Error {
                            kind: Phase1ErrorKind::IoError,
                            lba: region_lba,
                            detail: 0,
                        });
                    }
                }
            }
        }

        let error_count = errors.len() as u32;
        RECOVERY_LOG.log_phase_done(1, error_count);
        RECOVERY_AUDIT.record_phase_done(1, error_count);

        Ok(Phase1Report {
            errors,
            superblock,
            superblock_ok: superblock.is_some(),
            superblock_corrupt: superblock.is_none(),
            alloc_table_ok,
            blob_region_ok,
            lbas_checked,
        })
    }

    /// Returns the superblock LBA from a slot selection result.
    pub fn superblock_lba_from_slot(slot: &super::slot_recovery::SlotRecoveryResult) -> u64 {
        slot.superblock_lba
    }
}

// ── Unit tests ───────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_superblock_bad_magic() {
        let buf = [0u8; SUPERBLOCK_SIZE];
        let r = SuperblockDisk::from_bytes(&buf);
        assert!(matches!(r, Err(ExofsError::InvalidMagic)));
    }

    #[test]
    fn test_superblock_fields_validation() {
        let mut sb: SuperblockDisk = zero_pod();
        sb.block_size = 4096;
        sb.total_blocks = 1000;
        sb.free_blocks = 500;
        sb.blob_region_start = 100;
        sb.blob_region_end = 900;
        assert!(sb.block_size_valid());
        assert!(sb.free_blocks_valid());
        assert!(sb.blob_region_valid());
    }

    #[test]
    fn test_superblock_free_blocks_overflow() {
        let mut sb: SuperblockDisk = zero_pod();
        sb.total_blocks = 100;
        sb.free_blocks = 200;
        assert!(!sb.free_blocks_valid());
    }

    #[test]
    fn test_superblock_invalid_block_size() {
        let mut sb: SuperblockDisk = zero_pod();
        sb.block_size = 600; // Not a power of 2.
        assert!(!sb.block_size_valid());
    }

    #[test]
    fn test_phase1_report_clean() {
        let r = Phase1Report {
            errors: Vec::new(),
            superblock: None,
            superblock_ok: true,
            superblock_corrupt: false,
            alloc_table_ok: true,
            blob_region_ok: true,
            lbas_checked: 3,
        };
        assert!(r.is_clean());
        assert_eq!(r.error_count(), 0);
    }
}
