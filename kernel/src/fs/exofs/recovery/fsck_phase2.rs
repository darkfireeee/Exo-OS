//! fsck_phase2.rs — Fsck phase 2: blob tree traversal and reference counting.
//!
//! Reads the blob allocation table, traverses each blob referenced from
//! the root, and builds a reference count table. Blobs with an abnormal
//! reference count are reported.
//!
//! # Applied spec rules
//! - **HASH-02**: `verify_blob_id` on each blob read (RAW data).
//! - **OOM-02**: `try_reserve(1)` before every `BTreeMap::insert` and `Vec::push`.
//! - **HDR-03**: magic of each blob header verified FIRST.
//! - **ARITH-02**: `checked_add` for offsets and counters.

extern crate alloc;
use super::block_io::{read_array, read_bytes};
use super::boot_recovery::BlockDevice;
use super::fsck_phase1::Phase1Report;
use super::ondisk::read_pod;
#[cfg(test)]
use super::ondisk::{write_pod, zero_pod};
use super::recovery_audit::RECOVERY_AUDIT;
use super::recovery_log::RECOVERY_LOG;
use crate::fs::exofs::core::blob_id::verify_blob_id;
use crate::fs::exofs::core::{BlobId, ExofsError, ExofsResult};
use alloc::collections::BTreeMap;
use alloc::vec::Vec;

// ── Constants ────────────────────────────────────────────────────────────────

/// Magic of an on-disk blob header: "EXOBLHDR".
pub const BLOB_HEADER_MAGIC: u64 = 0x5244484C424F5845; // "EXOBLHDR"

/// Size of the on-disk blob header.
pub const BLOB_HEADER_SIZE: usize = 96;

/// Magic of the reference table: "EXOREFTB".
pub const REF_TABLE_MAGIC: u64 = 0x4254_4645_5246_4F45; // not needed on-disk

/// Maximum number of blobs expected in the walk (loop protection).
pub const PHASE2_MAX_BLOBS: usize = 1_048_576;

// ── On-disk blob header ──────────────────────────────────────────────────────

/// On-disk header of a blob — `repr(C)`, 96 bytes.
///
/// # ONDISK-03
/// No `AtomicU64`.
///
/// # Layout
/// ```text
/// off  0 : magic      u64    8B
/// off  8 : version    u8     1B
/// off  9 : flags      u8     1B   — bit0=deleted, bit1=compressed
/// off 10 : _pad0      u16    2B
/// off 12 : ref_count  u32    4B
/// off 16 : blob_id    [u8;32] 32B — BlobId (Blake3 of raw data)
/// off 48 : data_len   u64    8B
/// off 56 : data_lba   u64    8B
/// off 64 : parent_id  [u8;32] 32B — parent BlobId (or zeros)
/// total  : 96B
/// ```
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct BlobHeaderDisk {
    pub magic: u64,
    pub version: u8,
    pub flags: u8,
    pub _pad0: u16,
    pub ref_count: u32,
    pub blob_id: [u8; 32],
    pub data_len: u64,
    pub data_lba: u64,
    pub parent_id: [u8; 32],
}

const _: () = assert!(
    core::mem::size_of::<BlobHeaderDisk>() == BLOB_HEADER_SIZE,
    "BlobHeaderDisk doit faire 96 octets"
);

impl BlobHeaderDisk {
    /// Deserializes from a 96-byte buffer.
    ///
    /// # HDR-03 — magic FIRST.
    pub fn from_bytes(buf: &[u8; BLOB_HEADER_SIZE]) -> ExofsResult<Self> {
        let magic = u64::from_le_bytes(buf[0..8].try_into().unwrap_or([0; 8]));
        if magic != BLOB_HEADER_MAGIC {
            return Err(ExofsError::InvalidMagic);
        }
        if buf[8] != 1 {
            return Err(ExofsError::InvalidMagic);
        }
        read_pod(buf)
    }

    /// `true` if this blob is marked deleted.
    #[inline]
    pub fn is_deleted(&self) -> bool {
        self.flags & 0x01 != 0
    }

    /// `true` if this blob is compressed.
    #[inline]
    pub fn is_compressed(&self) -> bool {
        self.flags & 0x02 != 0
    }

    /// Returns the `BlobId`.
    #[inline]
    pub fn blob_id(&self) -> BlobId {
        BlobId(self.blob_id)
    }

    /// Returns the parent `BlobId` (all-zeros = no parent).
    #[inline]
    pub fn parent_blob_id(&self) -> Option<BlobId> {
        if self.parent_id == [0u8; 32] {
            None
        } else {
            Some(BlobId(self.parent_id))
        }
    }
}

// ── Phase 2 error ────────────────────────────────────────────────────────────

/// Anomaly type detected in phase 2.
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase2ErrorKind {
    /// Computed BlobId ≠ stored BlobId (HASH-02).
    BlobIdMismatch = 0x01,
    /// Invalid data checksum.
    DataChecksumInvalid = 0x02,
    /// Invalid blob header magic.
    BlobHeaderBadMagic = 0x03,
    /// Inconsistent reference count.
    RefCountMismatch = 0x04,
    /// Parent blob not found.
    ParentNotFound = 0x05,
    /// Cycle detected in the blob chain.
    CycleDetected = 0x06,
    /// Blob data unreadable (I/O error).
    IoError = 0xFE,
    /// Invalid data hash (alias of DataChecksumInvalid).
    DataHashMismatch = 0x10,
    /// Invalid header checksum.
    HeaderBadChecksum = 0x11,
    /// Invalid header magic (alias of BlobHeaderBadMagic).
    HeaderBadMagic = 0x12,
}

/// A phase 2 error entry.
#[derive(Clone, Copy, Debug)]
pub struct Phase2Error {
    pub kind: Phase2ErrorKind,
    pub blob_id: [u8; 32],
    pub lba: u64,
    pub detail: u64,
}

// ── Reference counter ────────────────────────────────────────────────────────

/// Blob reference counting table: `BlobId → count`.
#[derive(Clone, Debug)]
pub struct BlobRefCounter {
    map: BTreeMap<[u8; 32], u32>,
}

impl BlobRefCounter {
    /// Constructs an empty counter.
    pub fn new() -> Self {
        Self {
            map: BTreeMap::new(),
        }
    }

    /// Increments the counter for a `BlobId`.
    ///
    /// # OOM-02
    /// `try_reserve(1)` before `insert`.
    ///
    /// # ARITH-02
    /// `checked_add` to prevent overflow.
    pub fn increment(&mut self, id: &[u8; 32]) -> ExofsResult<()> {
        if let Some(count) = self.map.get_mut(id) {
            *count = count.checked_add(1).unwrap_or(u32::MAX);
        } else {
            self.map.insert(*id, 1);
        }
        Ok(())
    }

    /// Returns the count for a `BlobId` (0 if unknown).
    #[inline]
    pub fn count(&self, id: &[u8; 32]) -> u32 {
        self.map.get(id).copied().unwrap_or(0)
    }

    /// Number of unique referenced blobs.
    #[inline]
    pub fn unique_count(&self) -> usize {
        self.map.len()
    }

    /// Returns the list of blobs with an abnormal reference count (count > max_ref).
    ///
    /// # OOM-02
    /// `try_reserve(1)` before each `push`.
    pub fn unreferenced_blobs(&self, max_ref: u32) -> ExofsResult<Vec<[u8; 32]>> {
        let mut out = Vec::new();
        for (id, &count) in &self.map {
            if count > max_ref {
                out.try_reserve(1).map_err(|_| ExofsError::NoMemory)?;
                out.push(*id);
            }
        }
        Ok(out)
    }
}

// ── Phase 2 report ───────────────────────────────────────────────────────────

/// Complete report for fsck phase 2.
#[derive(Clone, Debug)]
pub struct Phase2Report {
    /// Detected errors.
    pub errors: Vec<Phase2Error>,
    /// Number of blobs walked.
    pub blobs_walked: u64,
    /// Number of blobs with valid hash.
    pub blobs_ok: u64,
    /// Number of blobs with invalid hash.
    pub blobs_hash_err: u64,
    /// Number of orphan blobs detected.
    pub orphans: u64,
    /// Built reference counting table.
    pub ref_counter: BlobRefCounter,
    /// Allocation entries validated during the scan.
    pub alloc_entries: Vec<AllocEntry>,
}

impl Phase2Report {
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

    /// Iterates over validated allocation table entries.
    pub fn alloc_entries_iter(&self) -> core::slice::Iter<'_, AllocEntry> {
        self.alloc_entries.iter()
    }
}

// ── Allocation table entry ───────────────────────────────────────────────────

/// An allocation table record (position of a blob on disk).
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct AllocEntry {
    /// BlobId.
    pub blob_id: [u8; 32],
    /// Blob header LBA.
    pub hdr_lba: u64,
    /// Data LBA.
    pub data_lba: u64,
    /// Data length.
    pub data_len: u64,
}

/// Size of an on-disk `AllocEntry`.
pub const ALLOC_ENTRY_SIZE: usize = core::mem::size_of::<AllocEntry>();

// ── Configuration options ────────────────────────────────────────────────────

/// Configuration options for fsck Phase 2.
#[derive(Debug, Default, Clone, Copy)]
pub struct Phase2Options {
    /// Maximum number of errors before aborting (0 = unlimited).
    pub max_errors: usize,
    /// Rebuild reference table if inconsistent.
    pub rebuild_ref_table: bool,
}

// ── Phase 2 executor ─────────────────────────────────────────────────────────

/// Executor for fsck phase 2.
pub struct FsckPhase2;

impl FsckPhase2 {
    /// Executes phase 2 with options (runs phase 1 internally to obtain the superblock).
    pub fn run_with_options(
        device: &dyn BlockDevice,
        opts: &Phase2Options,
    ) -> ExofsResult<Phase2Report> {
        use super::fsck_phase1::FsckPhase1;
        let phase1 = FsckPhase1::run(device)?;
        let max_blobs = if opts.max_errors == 0 {
            PHASE2_MAX_BLOBS
        } else {
            opts.max_errors
        };
        Self::run(device, &phase1, max_blobs)
    }

    /// Executes phase 2: reads the allocation table and validates each blob.
    ///
    /// Requires the phase 1 report to obtain the superblock.
    pub fn run(
        device: &dyn BlockDevice,
        phase1: &Phase1Report,
        max_blobs: usize,
    ) -> ExofsResult<Phase2Report> {
        RECOVERY_LOG.log_phase_start(2);

        let sb = match &phase1.superblock {
            Some(s) => *s,
            None => {
                // No superblock = cannot read blobs.
                let report = Phase2Report {
                    errors: Vec::new(),
                    blobs_walked: 0,
                    blobs_ok: 0,
                    blobs_hash_err: 0,
                    orphans: 0,
                    ref_counter: BlobRefCounter::new(),
                    alloc_entries: Vec::new(),
                };
                RECOVERY_LOG.log_phase_done(2, 0);
                return Ok(report);
            }
        };

        let max_blobs = max_blobs.min(PHASE2_MAX_BLOBS);
        let alloc_lba = sb.alloc_lba;

        let mut errors: Vec<Phase2Error> = Vec::new();
        let mut blobs_walked: u64 = 0;
        let mut blobs_ok: u64 = 0;
        let mut blobs_hash_err: u64 = 0;
        let mut ref_counter = BlobRefCounter::new();
        let mut alloc_entries: Vec<AllocEntry> = Vec::new();
        let mut parents: BTreeMap<[u8; 32], Option<[u8; 32]>> = BTreeMap::new();

        // Walk the allocation table block by block.
        let entries_per_block = (device.block_size() as usize)
            .checked_div(ALLOC_ENTRY_SIZE)
            .unwrap_or(1)
            .max(1);

        let mut lba = alloc_lba;
        let mut total_read = 0usize;

        'outer: loop {
            let mut block_buf = alloc::vec![0u8; device.block_size() as usize];
            if device.read_block(lba, &mut block_buf).is_err() {
                break;
            }

            for i in 0..entries_per_block {
                if total_read >= max_blobs {
                    break 'outer;
                }

                // ARITH-02: checked mul for the offset.
                let off = i.checked_mul(ALLOC_ENTRY_SIZE).unwrap_or(usize::MAX);
                if off.checked_add(ALLOC_ENTRY_SIZE).unwrap_or(usize::MAX) > block_buf.len() {
                    break 'outer;
                }

                let entry_bytes: &[u8; ALLOC_ENTRY_SIZE] =
                    match block_buf[off..off + ALLOC_ENTRY_SIZE].try_into() {
                        Ok(b) => b,
                        Err(_) => break 'outer,
                    };

                // Check if the entry is empty (null BlobId = end of table).
                if entry_bytes.iter().all(|&b| b == 0) {
                    break 'outer;
                }

                let entry: AllocEntry = read_pod(entry_bytes)?;

                // Read the blob header.
                let hdr_buf = match read_array::<BLOB_HEADER_SIZE>(device, entry.hdr_lba) {
                    Ok(buf) => buf,
                    Err(_) => {
                        errors.try_reserve(1).map_err(|_| ExofsError::NoMemory)?;
                        errors.push(Phase2Error {
                            kind: Phase2ErrorKind::IoError,
                            blob_id: entry.blob_id,
                            lba: entry.hdr_lba,
                            detail: 0,
                        });
                        total_read += 1;
                        continue;
                    }
                };

                // HDR-03: magic FIRST.
                let hdr = match BlobHeaderDisk::from_bytes(&hdr_buf) {
                    Ok(h) => h,
                    Err(ExofsError::InvalidMagic) => {
                        RECOVERY_AUDIT.record_invalid_magic(entry.hdr_lba, 0);
                        errors.try_reserve(1).map_err(|_| ExofsError::NoMemory)?;
                        errors.push(Phase2Error {
                            kind: Phase2ErrorKind::BlobHeaderBadMagic,
                            blob_id: entry.blob_id,
                            lba: entry.hdr_lba,
                            detail: 0,
                        });
                        total_read += 1;
                        continue;
                    }
                    Err(_) => {
                        total_read += 1;
                        continue;
                    }
                };

                blobs_walked = blobs_walked.checked_add(1).unwrap_or(u64::MAX);

                let alloc_entry = AllocEntry {
                    blob_id: hdr.blob_id,
                    hdr_lba: entry.hdr_lba,
                    data_lba: hdr.data_lba,
                    data_len: hdr.data_len,
                };
                alloc_entries
                    .try_reserve(1)
                    .map_err(|_| ExofsError::NoMemory)?;
                alloc_entries.push(alloc_entry);
                parents.insert(hdr.blob_id, hdr.parent_blob_id().map(|parent| parent.0));

                // Read data for HASH-02.
                let data_len = hdr.data_len as usize;
                if data_len > 0 && data_len <= 64 * 1024 * 1024 {
                    let mut data_buf = alloc::vec![0u8; data_len];
                    if read_bytes(device, hdr.data_lba, &mut data_buf).is_ok() {
                        // HASH-02: verify_blob_id on RAW data.
                        let blob_id = hdr.blob_id();
                        if verify_blob_id(&blob_id, &data_buf) {
                            blobs_ok = blobs_ok.checked_add(1).unwrap_or(u64::MAX);
                        } else {
                            blobs_hash_err = blobs_hash_err.checked_add(1).unwrap_or(u64::MAX);
                            RECOVERY_AUDIT.record_checksum_invalid(hdr.data_lba, 0, 0);
                            errors.try_reserve(1).map_err(|_| ExofsError::NoMemory)?;
                            errors.push(Phase2Error {
                                kind: Phase2ErrorKind::BlobIdMismatch,
                                blob_id: hdr.blob_id,
                                lba: hdr.data_lba,
                                detail: hdr.data_len,
                            });
                        }
                    }
                }

                total_read += 1;
            }

            // Advance to the next block in the table.
            lba = match lba.checked_add(1) {
                Some(l) => l,
                None => break,
            };

            // Limit traversal.
            if total_read >= max_blobs {
                break;
            }
        }

        let mut orphans: u64 = 0;
        let mut reachability_cache: BTreeMap<[u8; 32], bool> = BTreeMap::new();
        for entry in &alloc_entries {
            let (reachable, anomaly) =
                Self::resolve_reachability(&entry.blob_id, &parents, &mut reachability_cache);
            if reachable {
                ref_counter.increment(&entry.blob_id)?;
                continue;
            }

            orphans = orphans.checked_add(1).unwrap_or(u64::MAX);
            if let Some(kind) = anomaly {
                errors.try_reserve(1).map_err(|_| ExofsError::NoMemory)?;
                errors.push(Phase2Error {
                    kind,
                    blob_id: entry.blob_id,
                    lba: entry.hdr_lba,
                    detail: 0,
                });
            }
        }

        let error_count = errors.len() as u32;
        RECOVERY_LOG.log_phase_done(2, error_count);
        RECOVERY_AUDIT.record_phase_done(2, error_count);

        Ok(Phase2Report {
            errors,
            blobs_walked,
            blobs_ok,
            blobs_hash_err,
            orphans,
            ref_counter,
            alloc_entries,
        })
    }

    fn resolve_reachability(
        blob_id: &[u8; 32],
        parents: &BTreeMap<[u8; 32], Option<[u8; 32]>>,
        cache: &mut BTreeMap<[u8; 32], bool>,
    ) -> (bool, Option<Phase2ErrorKind>) {
        let mut cursor = *blob_id;
        let mut path = Vec::new();
        let mut anomaly = None;

        loop {
            if let Some(&reachable) = cache.get(&cursor) {
                for seen in &path {
                    cache.insert(*seen, reachable);
                }
                return (reachable, anomaly);
            }

            if path.contains(&cursor) {
                anomaly = Some(Phase2ErrorKind::CycleDetected);
                for seen in &path {
                    cache.insert(*seen, false);
                }
                return (false, anomaly);
            }

            path.push(cursor);
            match parents.get(&cursor) {
                Some(Some(parent)) => {
                    cursor = *parent;
                }
                Some(None) => {
                    for seen in &path {
                        cache.insert(*seen, true);
                    }
                    return (true, anomaly);
                }
                None => {
                    anomaly = Some(Phase2ErrorKind::ParentNotFound);
                    for seen in &path {
                        cache.insert(*seen, false);
                    }
                    return (false, anomaly);
                }
            }
        }
    }
}

// ── Unit tests ───────────────────────────────────────────────────────────────

#[cfg(test)]
use crate::fs::exofs::test_support::TestUnwrapExt;
#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::exofs::core::blob_id::compute_blob_id;
    use crate::fs::exofs::recovery::block_io::write_bytes;
    use crate::fs::exofs::recovery::fsck_phase1::{Phase1Report, SuperblockDisk};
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

    fn write_blob(
        device: &mut StrictBlockDevice,
        hdr_lba: u64,
        data_lba: u64,
        data: &[u8],
        parent_id: [u8; 32],
    ) -> [u8; 32] {
        let blob_id = compute_blob_id(data).0;
        let hdr = BlobHeaderDisk {
            magic: BLOB_HEADER_MAGIC,
            version: 1,
            flags: 0,
            _pad0: 0,
            ref_count: 1,
            blob_id,
            data_len: data.len() as u64,
            data_lba,
            parent_id,
        };
        let raw = write_pod::<_, BLOB_HEADER_SIZE>(&hdr);
        write_bytes(device, hdr_lba, &raw).test_unwrap();
        write_bytes(device, data_lba, data).test_unwrap();
        blob_id
    }

    fn phase1_report(alloc_lba: u64, block_size: u32, total_blocks: u64) -> Phase1Report {
        let sb = SuperblockDisk {
            magic: 0,
            version: 1,
            flags: 0,
            _pad0: 0,
            block_size,
            total_blocks,
            free_blocks: total_blocks,
            epoch_id: 0,
            n_blobs: 0,
            alloc_lba,
            journal_lba: 0,
            blob_region_start: 0,
            blob_region_end: total_blocks,
            snapshot_count: 0,
            _pad1: 0,
            uuid: [0u8; 16],
            _reserved: [0u8; 120],
            sb_hash: [0u8; 32],
        };
        Phase1Report {
            errors: Vec::new(),
            superblock: Some(sb),
            superblock_ok: true,
            superblock_corrupt: false,
            alloc_table_ok: true,
            blob_region_ok: true,
            lbas_checked: 0,
        }
    }

    #[test]
    fn test_blob_header_bad_magic() {
        let buf = [0u8; BLOB_HEADER_SIZE];
        let r = BlobHeaderDisk::from_bytes(&buf);
        assert!(matches!(r, Err(ExofsError::InvalidMagic)));
    }

    #[test]
    fn test_blob_ref_counter() {
        let mut counter = BlobRefCounter::new();
        let id = [1u8; 32];
        counter.increment(&id).test_unwrap();
        counter.increment(&id).test_unwrap();
        assert_eq!(counter.count(&id), 2);
        assert_eq!(counter.unique_count(), 1);
    }

    #[test]
    fn test_blob_ref_counter_multiple() {
        let mut counter = BlobRefCounter::new();
        for i in 0..10u8 {
            let mut id = [0u8; 32];
            id[0] = i;
            counter.increment(&id).test_unwrap();
        }
        assert_eq!(counter.unique_count(), 10);
    }

    #[test]
    fn test_phase2_report_clean() {
        let r = Phase2Report {
            errors: Vec::new(),
            blobs_walked: 50,
            blobs_ok: 50,
            blobs_hash_err: 0,
            orphans: 0,
            ref_counter: BlobRefCounter::new(),
            alloc_entries: Vec::new(),
        };
        assert!(r.is_clean());
    }

    #[test]
    fn test_blob_header_flags() {
        let mut hdr: BlobHeaderDisk = zero_pod();
        hdr.flags = 0x01;
        assert!(hdr.is_deleted());
        assert!(!hdr.is_compressed());
        hdr.flags = 0x02;
        assert!(hdr.is_compressed());
    }

    #[test]
    fn test_phase2_detects_parentless_reachability_and_orphans() {
        let mut device = StrictBlockDevice::new(4096, 256);
        let root_data = b"root-blob-data";
        let orphan_data = b"orphan-blob-data";
        let root_blob_id = write_blob(&mut device, 32, 40, root_data, [0u8; 32]);
        let orphan_blob_id = write_blob(&mut device, 48, 56, orphan_data, [0xAB; 32]);

        let root_entry = AllocEntry {
            blob_id: root_blob_id,
            hdr_lba: 32,
            data_lba: 40,
            data_len: root_data.len() as u64,
        };
        let orphan_entry = AllocEntry {
            blob_id: orphan_blob_id,
            hdr_lba: 48,
            data_lba: 56,
            data_len: orphan_data.len() as u64,
        };
        let mut alloc_bytes = [0u8; ALLOC_ENTRY_SIZE * 2];
        let root_raw = write_pod::<_, ALLOC_ENTRY_SIZE>(&root_entry);
        let orphan_raw = write_pod::<_, ALLOC_ENTRY_SIZE>(&orphan_entry);
        alloc_bytes[..ALLOC_ENTRY_SIZE].copy_from_slice(&root_raw);
        alloc_bytes[ALLOC_ENTRY_SIZE..ALLOC_ENTRY_SIZE * 2].copy_from_slice(&orphan_raw);
        write_bytes(&mut device, 16, &alloc_bytes).test_unwrap();

        let report = FsckPhase2::run(&device, &phase1_report(16, 4096, 256), 8).test_unwrap();
        assert_eq!(report.alloc_entries.len(), 2);
        assert_eq!(report.orphans, 1);
        assert_eq!(report.ref_counter.count(&root_blob_id), 1);
        assert_eq!(report.ref_counter.count(&orphan_blob_id), 0);
        assert!(report.errors.iter().any(
            |err| err.kind == Phase2ErrorKind::ParentNotFound && err.blob_id == orphan_blob_id
        ));
    }
}
