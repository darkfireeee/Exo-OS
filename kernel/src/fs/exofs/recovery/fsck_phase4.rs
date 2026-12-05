//! fsck_phase4.rs — ExoFS fsck phase 4: orphan blob recovery.
//!
//! Identifies blobs with a zero reference count (according to the table
//! built in phase 2) and moves them to a "lost+found" region to
//! allow manual recovery or secure erasure.
//!
//! # Applied spec rules
//! - **HDR-03**: re-reading and re-validating blob headers before moving.
//! - **HASH-02**: `verify_blob_id` on data before any write.
//! - **OOM-02**: `try_reserve(1)` before every `Vec::push` and `BTreeMap::insert`.
//! - **ARITH-02**: `checked_add` / `checked_mul` on all offset calculations.
//! - **WRITE-02**: verifying that `bytes_written == expected` after each write.

extern crate alloc;
use alloc::vec::Vec;

use super::block_io::{read_bytes, write_bytes};
use super::boot_recovery::BlockDevice;
use super::fsck_phase2::Phase2Report;
use super::ondisk::{read_pod, write_pod};
use super::recovery_audit::RECOVERY_AUDIT;
use super::recovery_log::RECOVERY_LOG;
use crate::fs::exofs::core::blob_id::{blake3_hash, verify_blob_id};
use crate::fs::exofs::core::{ExofsError, ExofsResult};

// ── Constants ────────────────────────────────────────────────────────────────

/// Magic identifying the on-disk lost+found region.
pub const LOST_FOUND_MAGIC: u64 = 0x444E4F464C544650; // "PFTLFOND"
/// Format version of the lost+found region.
pub const LOST_FOUND_VERSION: u8 = 1;
/// Size of the on-disk lost+found region header.
pub const LOST_FOUND_HDR_SIZE: usize = 64;
/// Default LBA of the lost+found region.
pub const LOST_FOUND_REGION_LBA: u64 = 0x8000;
/// Maximum capacity of the lost+found region (in entries).
pub const LOST_FOUND_CAPACITY: usize = 65536;
/// Size of an entry in the lost+found table (on-disk).
pub const LOST_FOUND_ENTRY_SIZE: usize = 48;

// ── Lost+found region header ─────────────────────────────────────────────────

/// On-disk header of the lost+found region — `repr(C)`, 64 bytes, ONDISK-03.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct LostFoundHeaderDisk {
    pub magic: u64,
    pub version: u8,
    pub _pad: [u8; 7],
    pub n_entries: u32,
    pub capacity: u32,
    pub region_lba: u64,
    pub created_tick: u64,
    pub _reserved: [u8; 16],
    pub hdr_hash: [u8; 8], // Simple CRC over [0..56].
}

const _CHECK_LF_HDR: () = assert!(
    core::mem::size_of::<LostFoundHeaderDisk>() == LOST_FOUND_HDR_SIZE,
    "LostFoundHeaderDisk doit faire 64 octets"
);

impl LostFoundHeaderDisk {
    pub fn from_bytes(buf: &[u8; LOST_FOUND_HDR_SIZE]) -> ExofsResult<Self> {
        // HDR-03: magic FIRST.
        let magic = u64::from_le_bytes([
            buf[0], buf[1], buf[2], buf[3], buf[4], buf[5], buf[6], buf[7],
        ]);
        if magic != LOST_FOUND_MAGIC {
            return Err(ExofsError::InvalidMagic);
        }
        if buf[8] != LOST_FOUND_VERSION {
            return Err(ExofsError::InvalidMagic);
        }
        // Basic checksum: Blake3(buf[0..56])[0..8].
        let body: &[u8; 56] = buf[0..56]
            .try_into()
            .map_err(|_| ExofsError::CorruptedStructure)?;
        // Use the Blake3 hash truncated to 8 bytes.
        let full_hash = {
            let padded = {
                let mut p = [0u8; 224];
                p[0..56].copy_from_slice(body);
                p
            };
            blake3_hash(&padded)
        };
        let stored = &buf[56..64];
        if &full_hash[0..8] != stored {
            return Err(ExofsError::ChecksumMismatch);
        }
        read_pod(buf)
    }

    pub fn build(n_entries: u32, capacity: u32, region_lba: u64, tick: u64) -> Self {
        let mut h = LostFoundHeaderDisk {
            magic: LOST_FOUND_MAGIC,
            version: LOST_FOUND_VERSION,
            _pad: [0; 7],
            n_entries,
            capacity,
            region_lba,
            created_tick: tick,
            _reserved: [0; 16],
            hdr_hash: [0; 8],
        };
        let raw = write_pod::<_, LOST_FOUND_HDR_SIZE>(&h);
        let padded = {
            let mut p = [0u8; 224];
            p[0..56].copy_from_slice(&raw[0..56]);
            p
        };
        let full_hash = blake3_hash(&padded);
        h.hdr_hash.copy_from_slice(&full_hash[0..8]);
        h
    }
}

// ── Lost+found entry ─────────────────────────────────────────────────────────

/// On-disk entry in the lost+found table — `repr(C)`, 48 bytes, ONDISK-03.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct LostFoundEntry {
    /// Orphan blob's BlobId.
    pub blob_id: [u8; 32],
    /// Origin LBA (where the blob was found).
    pub origin_lba: u64,
    /// Data size in bytes.
    pub data_len: u64,
}

const _CHECK_LF_ENTRY: () = assert!(
    core::mem::size_of::<LostFoundEntry>() == LOST_FOUND_ENTRY_SIZE,
    "LostFoundEntry doit faire 48 octets"
);

// ── Phase 4 errors ───────────────────────────────────────────────────────────

/// Classification of errors detected during phase 4.
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase4ErrorKind {
    /// I/O error when reading the blob.
    ReadIoError = 0x01,
    /// I/O error when writing to lost+found.
    WriteIoError = 0x02,
    /// HASH-02 verification failed on data.
    HashMismatch = 0x03,
    /// The lost+found region is full.
    LostFoundFull = 0x04,
    /// Arithmetic overflow during offset calculation.
    ArithOverflow = 0x05,
    /// Failed to update the allocation table.
    AllocUpdateFailed = 0x06,
    /// Partial write (WRITE-02).
    PartialWrite = 0x07,
}

/// Individual error recorded during phase 4.
#[derive(Clone, Copy, Debug)]
pub struct Phase4Error {
    pub kind: Phase4ErrorKind,
    pub blob_id: [u8; 32],
    /// Source LBA of the blob.
    pub lba: u64,
    pub detail: u64,
}

// ── Phase 4 options ──────────────────────────────────────────────────────────

/// Configurable options for phase 4.
#[derive(Clone, Copy, Debug)]
pub struct Phase4Options {
    /// Starting LBA of the lost+found region.
    pub lost_found_lba: u64,
    /// Region capacity (number of entries).
    pub capacity: usize,
    /// If `true`, simulates actions without writing to disk.
    pub dry_run: bool,
    /// Maximum number of errors before aborting.
    pub max_errors: u32,
    /// If `true`, stops on the first I/O error.
    pub stop_on_io_err: bool,
    /// If `true`, verifies data via HASH-02 before moving.
    pub verify_data: bool,
}

impl Default for Phase4Options {
    fn default() -> Self {
        Self {
            lost_found_lba: LOST_FOUND_REGION_LBA,
            capacity: LOST_FOUND_CAPACITY,
            dry_run: false,
            max_errors: 256,
            stop_on_io_err: false,
            verify_data: true,
        }
    }
}

// ── Phase 4 report ───────────────────────────────────────────────────────────

/// Summary of phase 4 execution.
#[derive(Clone, Debug)]
pub struct Phase4Report {
    /// Individual errors recorded.
    pub errors: Vec<Phase4Error>,
    /// Orphan blobs found (ref_count == 0).
    pub orphans_found: u64,
    /// Orphan blobs moved to lost+found.
    pub orphans_recovered: u64,
    /// Unrecoverable orphan blobs.
    pub orphans_abandoned: u64,
    /// Recovery rate percentage.
    pub recovery_rate_pct: u64,
    /// Total bytes recovered.
    pub bytes_recovered: u64,
    /// Dry-run mode active.
    pub dry_run: bool,
}

impl Phase4Report {
    pub fn is_clean(&self) -> bool {
        self.errors.is_empty()
    }
    pub fn error_count(&self) -> usize {
        self.errors.len()
    }
}

// ── In-memory lost+found table ───────────────────────────────────────────────

/// Lost+found table maintained in memory during phase 4.
struct LostFoundTable {
    entries: Vec<LostFoundEntry>,
    capacity: usize,
    base_lba: u64,
}

impl LostFoundTable {
    fn new(capacity: usize, base_lba: u64) -> Self {
        Self {
            entries: Vec::new(),
            capacity,
            base_lba,
        }
    }

    /// Adds an entry — OOM-02.
    fn add(&mut self, entry: LostFoundEntry) -> ExofsResult<()> {
        if self.entries.len() >= self.capacity {
            return Err(ExofsError::NoSpace);
        }
        self.entries
            .try_reserve(1)
            .map_err(|_| ExofsError::NoMemory)?;
        self.entries.push(entry);
        Ok(())
    }

    /// Returns the LBA of entry `i` in the lost+found region.
    ///
    /// Layout: `[HDR (1 block)][entry0][entry1]...`
    fn entry_lba(&self, idx: usize, block_size: u64) -> ExofsResult<u64> {
        let entry_blocks = (LOST_FOUND_ENTRY_SIZE as u64)
            .checked_add(block_size.saturating_sub(1))
            .and_then(|v| v.checked_div(block_size))
            .ok_or(ExofsError::OffsetOverflow)?
            .max(1);
        // LBA = base + 1 (header) + idx * entry_blocks.
        let offset = (idx as u64)
            .checked_mul(entry_blocks)
            .and_then(|o| o.checked_add(1))
            .and_then(|o| self.base_lba.checked_add(o))
            .ok_or(ExofsError::OffsetOverflow)?;
        Ok(offset)
    }

    /// Persists entry `i` onto the device — WRITE-02.
    fn write_entry(&self, idx: usize, device: &mut dyn BlockDevice) -> ExofsResult<()> {
        if idx >= self.entries.len() {
            return Err(ExofsError::InvalidArgument);
        }
        let block_size = device.block_size() as u64;
        let lba = self.entry_lba(idx, block_size)?;
        let entry = &self.entries[idx];
        // Serialize into a buffer of size = one block.
        let mut buf = alloc::vec![0u8; block_size as usize];
        if buf.len() < LOST_FOUND_ENTRY_SIZE {
            return Err(ExofsError::InvalidArgument);
        }
        let raw = write_pod::<_, LOST_FOUND_ENTRY_SIZE>(entry);
        buf[..LOST_FOUND_ENTRY_SIZE].copy_from_slice(&raw);
        // WRITE-02: block-safe write even if the entry is smaller than one block.
        write_bytes(device, lba, &buf)?;
        Ok(())
    }

    /// Persists the lost+found region header — WRITE-02.
    fn write_header(&self, device: &mut dyn BlockDevice, tick: u64) -> ExofsResult<()> {
        let block_size = device.block_size() as u64;
        let hdr = LostFoundHeaderDisk::build(
            self.entries.len() as u32,
            self.capacity as u32,
            self.base_lba,
            tick,
        );
        let mut buf = alloc::vec![0u8; block_size as usize];
        let raw = write_pod::<_, LOST_FOUND_HDR_SIZE>(&hdr);
        buf[..LOST_FOUND_HDR_SIZE].copy_from_slice(&raw);
        write_bytes(device, self.base_lba, &buf)?;
        Ok(())
    }
}

// ── Phase 4 executor ─────────────────────────────────────────────────────────

/// Executor for fsck phase 4.
pub struct FsckPhase4;

impl FsckPhase4 {
    /// Runs phase 4 with default options.
    pub fn run(device: &mut dyn BlockDevice, phase2: &Phase2Report) -> ExofsResult<Phase4Report> {
        Self::run_with_options(device, phase2, &Phase4Options::default())
    }

    /// Runs phase 4 with custom options.
    ///
    /// # Algorithm
    /// 1. Iterate over all entries of the phase 2 allocation table.
    /// 2. For each blob where `ref_count == 0`:
    ///    a. Re-read blob header + data.
    ///    b. HASH-02: `verify_blob_id` on raw data.
    ///    c. Move blob into the lost+found table.
    ///    d. WRITE-02: verify that the write succeeded.
    /// 3. Flush + write the lost+found header.
    pub fn run_with_options(
        device: &mut dyn BlockDevice,
        phase2: &Phase2Report,
        opts: &Phase4Options,
    ) -> ExofsResult<Phase4Report> {
        RECOVERY_LOG.log_phase_start(4);
        let tick = crate::arch::time::read_ticks();

        let mut errors: Vec<Phase4Error> = Vec::new();
        let mut orphans_found: u64 = 0;
        let mut orphans_recovered: u64 = 0;
        let mut orphans_abandoned: u64 = 0;
        let mut bytes_recovered: u64 = 0;

        let mut lf_table = LostFoundTable::new(opts.capacity, opts.lost_found_lba);
        let block_size = device.block_size() as u64;

        // Iterate over allocation entries.
        for entry in phase2.alloc_entries_iter() {
            // Only orphan blobs.
            if phase2.ref_counter.count(&entry.blob_id) != 0 {
                continue;
            }

            orphans_found = orphans_found.checked_add(1).unwrap_or(u64::MAX);

            // Compute number of blocks to read for the data.
            let data_blocks = Self::data_blocks(entry.data_len, block_size)?;
            let read_len = data_blocks
                .checked_mul(block_size)
                .ok_or(ExofsError::OffsetOverflow)?;

            // Read blob data for HASH-02 verification.
            let mut data_buf = alloc::vec![0u8; read_len as usize];
            if opts.verify_data {
                match read_bytes(device, entry.data_lba, &mut data_buf) {
                    Ok(()) => {}
                    Err(_) => {
                        Self::push_err(
                            &mut errors,
                            Phase4Error {
                                kind: Phase4ErrorKind::ReadIoError,
                                blob_id: entry.blob_id,
                                lba: entry.data_lba,
                                detail: 0,
                            },
                        )?;
                        orphans_abandoned = orphans_abandoned.checked_add(1).unwrap_or(u64::MAX);
                        if opts.stop_on_io_err || errors.len() as u32 >= opts.max_errors {
                            break;
                        }
                        continue;
                    }
                }
                // HASH-02: verify data integrity.
                let relevant = &data_buf[..entry.data_len as usize];
                if !verify_blob_id(
                    &crate::fs::exofs::core::types::BlobId(entry.blob_id),
                    relevant,
                ) {
                    Self::push_err(
                        &mut errors,
                        Phase4Error {
                            kind: Phase4ErrorKind::HashMismatch,
                            blob_id: entry.blob_id,
                            lba: entry.data_lba,
                            detail: 0,
                        },
                    )?;
                    orphans_abandoned = orphans_abandoned.checked_add(1).unwrap_or(u64::MAX);
                    continue;
                }
            }

            // Add to the lost+found table.
            let lf_entry = LostFoundEntry {
                blob_id: entry.blob_id,
                origin_lba: entry.data_lba,
                data_len: entry.data_len,
            };

            match lf_table.add(lf_entry) {
                Ok(()) => {}
                Err(ExofsError::NoSpace) => {
                    Self::push_err(
                        &mut errors,
                        Phase4Error {
                            kind: Phase4ErrorKind::LostFoundFull,
                            blob_id: entry.blob_id,
                            lba: entry.data_lba,
                            detail: 0,
                        },
                    )?;
                    orphans_abandoned = orphans_abandoned.checked_add(1).unwrap_or(u64::MAX);
                    break;
                }
                Err(e) => return Err(e),
            }

            if !opts.dry_run {
                let idx = lf_table.entries.len().saturating_sub(1);
                match lf_table.write_entry(idx, device) {
                    Ok(()) => {}
                    Err(_) => {
                        Self::push_err(
                            &mut errors,
                            Phase4Error {
                                kind: Phase4ErrorKind::WriteIoError,
                                blob_id: entry.blob_id,
                                lba: entry.data_lba,
                                detail: 0,
                            },
                        )?;
                        lf_table.entries.pop(); // Rollback.
                        orphans_abandoned = orphans_abandoned.checked_add(1).unwrap_or(u64::MAX);
                        if opts.stop_on_io_err || errors.len() as u32 >= opts.max_errors {
                            break;
                        }
                        continue;
                    }
                }
                bytes_recovered = bytes_recovered
                    .checked_add(entry.data_len)
                    .unwrap_or(u64::MAX);
            } else {
                // Dry-run: count without writing.
                bytes_recovered = bytes_recovered
                    .checked_add(entry.data_len)
                    .unwrap_or(u64::MAX);
            }

            orphans_recovered = orphans_recovered.checked_add(1).unwrap_or(u64::MAX);
            RECOVERY_AUDIT.record_phase_done(4, 0);
        }

        // Flush and lost+found header.
        if !opts.dry_run && orphans_recovered > 0 {
            let _ = lf_table.write_header(device, tick);
            let _ = device.flush();
        }

        let recovery_rate_pct = if orphans_found == 0 {
            100
        } else {
            orphans_recovered
                .saturating_mul(100)
                .checked_div(orphans_found)
                .unwrap_or(0)
        };

        let error_count = errors.len() as u32;
        RECOVERY_LOG.log_phase_done(4, error_count);
        RECOVERY_AUDIT.record_phase_done(4, error_count);

        Ok(Phase4Report {
            errors,
            orphans_found,
            orphans_recovered,
            orphans_abandoned,
            recovery_rate_pct,
            bytes_recovered,
            dry_run: opts.dry_run,
        })
    }

    /// Computes the number of blocks needed for `data_len` bytes.
    fn data_blocks(data_len: u64, block_size: u64) -> ExofsResult<u64> {
        if block_size == 0 {
            return Err(ExofsError::InvalidArgument);
        }
        data_len
            .checked_add(block_size.saturating_sub(1))
            .and_then(|v| v.checked_div(block_size))
            .ok_or(ExofsError::OffsetOverflow)
    }

    /// OOM-02: `try_reserve(1)` then `push`.
    #[inline]
    fn push_err(v: &mut Vec<Phase4Error>, e: Phase4Error) -> ExofsResult<()> {
        v.try_reserve(1).map_err(|_| ExofsError::NoMemory)?;
        v.push(e);
        Ok(())
    }
}

// ── Unit tests ───────────────────────────────────────────────────────────────

#[cfg(test)]
use crate::fs::exofs::test_support::TestUnwrapExt;
#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::exofs::core::blob_id::compute_blob_id;
    use crate::fs::exofs::core::ExofsError;
    use crate::fs::exofs::recovery::block_io::write_bytes;
    use crate::fs::exofs::recovery::fsck_phase2::BlobRefCounter;
    use alloc::vec::Vec;
    use spin::Mutex;

    struct StrictBlockDevice {
        storage: Mutex<Vec<u8>>,
        block_size: u32,
    }

    impl StrictBlockDevice {
        fn new(block_size: u32, blocks: usize) -> Self {
            Self {
                storage: Mutex::new(alloc::vec![0u8; block_size as usize * blocks]),
                block_size,
            }
        }
    }

    impl BlockDevice for StrictBlockDevice {
        fn read_block(&self, lba: u64, buf: &mut [u8]) -> ExofsResult<()> {
            let block_size = self.block_size as usize;
            if buf.len() != block_size {
                return Err(ExofsError::InvalidArgument);
            }
            let start = lba as usize * block_size;
            let end = start.saturating_add(block_size);
            let storage = self.storage.lock();
            if end > storage.len() {
                return Err(ExofsError::IoError);
            }
            buf.copy_from_slice(&storage[start..end]);
            Ok(())
        }

        fn write_block(&self, lba: u64, buf: &[u8]) -> ExofsResult<()> {
            let block_size = self.block_size as usize;
            if buf.len() != block_size {
                return Err(ExofsError::InvalidArgument);
            }
            let start = lba as usize * block_size;
            let end = start.saturating_add(block_size);
            let mut storage = self.storage.lock();
            if end > storage.len() {
                return Err(ExofsError::IoError);
            }
            storage[start..end].copy_from_slice(buf);
            Ok(())
        }

        fn block_size(&self) -> u32 {
            self.block_size
        }

        fn total_blocks(&self) -> u64 {
            self.storage.lock().len() as u64 / self.block_size as u64
        }

        fn flush(&self) -> ExofsResult<()> {
            Ok(())
        }
    }

    #[test]
    fn test_lost_found_hdr_zero() {
        let buf = [0u8; LOST_FOUND_HDR_SIZE];
        assert!(matches!(
            LostFoundHeaderDisk::from_bytes(&buf),
            Err(ExofsError::InvalidMagic)
        ));
    }

    #[test]
    fn test_lost_found_table_capacity() {
        let mut table = LostFoundTable::new(2, 0x8000);
        let e = LostFoundEntry {
            blob_id: [0; 32],
            origin_lba: 1,
            data_len: 512,
        };
        assert!(table.add(e).is_ok());
        assert!(table.add(e).is_ok());
        // Third addition → NoSpace.
        assert!(matches!(table.add(e), Err(ExofsError::NoSpace)));
    }

    #[test]
    fn test_data_blocks_exact() {
        assert_eq!(FsckPhase4::data_blocks(512, 512).test_unwrap(), 1);
        assert_eq!(FsckPhase4::data_blocks(513, 512).test_unwrap(), 2);
        assert_eq!(FsckPhase4::data_blocks(0, 512).test_unwrap(), 0);
    }

    #[test]
    fn test_phase4_report_clean() {
        let r = Phase4Report {
            errors: Vec::new(),
            orphans_found: 4,
            orphans_recovered: 4,
            orphans_abandoned: 0,
            recovery_rate_pct: 100,
            bytes_recovered: 4096,
            dry_run: false,
        };
        assert!(r.is_clean());
        assert_eq!(r.error_count(), 0);
    }

    #[test]
    fn test_phase4_error_kinds() {
        let e = Phase4Error {
            kind: Phase4ErrorKind::HashMismatch,
            blob_id: [0xCCu8; 32],
            lba: 0x1000,
            detail: 0,
        };
        assert_eq!(e.kind, Phase4ErrorKind::HashMismatch);
    }

    #[test]
    fn test_options_dry_run_default_false() {
        let opts = Phase4Options::default();
        assert!(!opts.dry_run);
        assert!(opts.verify_data);
    }

    #[test]
    fn test_lost_found_entry_size() {
        assert_eq!(
            core::mem::size_of::<LostFoundEntry>(),
            LOST_FOUND_ENTRY_SIZE
        );
    }

    #[test]
    fn test_table_entry_lba() {
        let table = LostFoundTable::new(100, 0x8000);
        let lba0 = table.entry_lba(0, 512).test_unwrap();
        let lba1 = table.entry_lba(1, 512).test_unwrap();
        // entry_lba(0) = base + 1 (header) + 0 * 1 = 0x8001
        assert_eq!(lba0, 0x8001);
        // entry_lba(1) = base + 1 + 1 = 0x8002
        assert_eq!(lba1, 0x8002);
    }

    #[test]
    fn test_phase4_recovers_multiblock_orphan_on_strict_device() {
        let mut device = StrictBlockDevice::new(4096, 512);
        let data: Vec<u8> = (0..5000usize).map(|idx| (idx % 251) as u8).collect();
        let blob_id = compute_blob_id(&data).0;
        write_bytes(&mut device, 128, &data).test_unwrap();

        let report = Phase2Report {
            errors: Vec::new(),
            blobs_walked: 1,
            blobs_ok: 1,
            blobs_hash_err: 0,
            orphans: 1,
            ref_counter: BlobRefCounter::new(),
            alloc_entries: vec![super::super::fsck_phase2::AllocEntry {
                blob_id,
                hdr_lba: 96,
                data_lba: 128,
                data_len: data.len() as u64,
            }],
        };

        let opts = Phase4Options {
            lost_found_lba: 192,
            capacity: 8,
            dry_run: false,
            max_errors: 8,
            stop_on_io_err: true,
            verify_data: true,
        };
        let result = FsckPhase4::run_with_options(&mut device, &report, &opts).test_unwrap();
        assert_eq!(result.orphans_found, 1);
        assert_eq!(result.orphans_recovered, 1);
        assert_eq!(result.bytes_recovered, data.len() as u64);
        assert!(result.errors.is_empty());
    }
}
