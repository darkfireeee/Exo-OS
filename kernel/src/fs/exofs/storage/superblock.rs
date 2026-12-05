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
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use crate::fs::exofs::core::blob_id::blake3_hash;
use crate::fs::exofs::core::{DiskOffset, EpochId, ExofsError, ExofsResult};
use crate::fs::exofs::storage::layout::{BLOCK_SIZE, HEAP_START_OFFSET};
use crate::fs::exofs::storage::storage_stats::STORAGE_STATS;
use crate::scheduler::sync::spinlock::SpinLock;
use core::fmt;

// ─────────────────────────────────────────────────────────────
// Constants
// ─────────────────────────────────────────────────────────────

/// ExoFS Magic: "EXOF"
pub const EXOFS_MAGIC: u32 = 0x4558_4F46;

/// Format major version
pub const FORMAT_VERSION_MAJOR: u16 = 1;

/// Format minor version
pub const FORMAT_VERSION_MINOR: u16 = 0;

/// Size of the on-disk superblock structure: 512 bytes (1/8 of BLOCK_SIZE).
pub const SUPERBLOCK_DISK_SIZE: usize = 512;

/// Number of superblock mirrors (BACKUP-01)
pub const SB_MIRROR_COUNT: usize = 3;

/// Primary mirror offset (block 0)
pub const SB_PRIMARY_OFFSET: u64 = 0;

/// Secondary mirror offset (block 3 = 12 KB)
pub const SB_SECONDARY_OFFSET: u64 = 3 * BLOCK_SIZE as u64;

/// Tertiary mirror offset (disk end - 4 KB)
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
    /// Compression enabled on the volume.
    pub const COMPRESSION: u64 = 1 << 0;
    /// Deduplication enabled on the volume.
    pub const DEDUP: u64 = 1 << 1;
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

/// Compatible flags (R/O mount allowed if unsupported)
pub mod compat_flags {
    pub const SNAPSHOTS: u64 = 1 << 0;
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

    /// FIX-F1: true if the volume is encrypted (incompat flag ENCRYPTION).
    #[inline]
    pub fn is_encrypted(&self) -> bool {
        self.incompat_flags & incompat_flags::ENCRYPTION != 0
    }

    /// FIX-F1: stores the **wrapped** volume key in the reserved `_pad1` area
    /// (included in the checksum) and enables the ENCRYPTION flag. Called by mkfs.
    /// `finalize()` must be called afterwards to recompute the checksum.
    pub fn set_wrapped_volume_key(
        &mut self,
        wrapped: &[u8; crate::fs::exofs::crypto::at_rest::WRAPPED_VK_LEN],
    ) {
        self._pad1[..wrapped.len()].copy_from_slice(wrapped);
        self.incompat_flags |= incompat_flags::ENCRYPTION;
    }

    /// FIX-F1: reads the wrapped volume key if the volume is encrypted.
    pub fn wrapped_volume_key(
        &self,
    ) -> Option<[u8; crate::fs::exofs::crypto::at_rest::WRAPPED_VK_LEN]> {
        if !self.is_encrypted() {
            return None;
        }
        const N: usize = crate::fs::exofs::crypto::at_rest::WRAPPED_VK_LEN;
        let mut out = [0u8; N];
        out.copy_from_slice(&self._pad1[..N]);
        Some(out)
    }

    /// Creates an initialized superblock for a new volume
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

/// Index of a superblock mirror
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MirrorSlot {
    Primary = 0,
    Secondary = 1,
    Tertiary = 2,
}

impl MirrorSlot {
    pub fn from_index(i: usize) -> Option<Self> {
        match i {
            0 => Some(Self::Primary),
            1 => Some(Self::Secondary),
            2 => Some(Self::Tertiary),
            _ => None,
        }
    }
}

/// State of the SuperblockManager
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SbManagerState {
    Uninitialized,
    Mounted,
    Dirty,
    Shutdown,
}

/// In-memory version of the superblock (with AtomicXxx for live counters)
pub struct SuperblockInMemory {
    /// Copy of the on-disk structure (protected by SpinLock)
    pub disk_copy: SpinLock<ExoSuperblockDisk>,
    /// Current epoch (live counter — AtomicU64 OK in RAM)
    pub epoch: AtomicU64,
    /// Object count (live)
    pub live_object_count: AtomicU64,
    /// Blob count (live)
    pub live_blob_count: AtomicU64,
    /// Free bytes (live)
    pub live_free_bytes: AtomicU64,
    /// Dirty flag (commit needed)
    pub dirty: AtomicBool,
    /// Manager state
    pub state: SpinLock<SbManagerState>,
    /// Offsets of the 3 mirrors on disk
    pub mirror_offsets: [DiskOffset; SB_MIRROR_COUNT],
}

impl SuperblockInMemory {
    fn new(disk: ExoSuperblockDisk, offsets: [DiskOffset; SB_MIRROR_COUNT]) -> Self {
        let epoch = disk.epoch_current;
        let objects = disk.object_count;
        let blobs = disk.blob_count;
        let free = disk.free_bytes;

        Self {
            disk_copy: SpinLock::new(disk),
            epoch: AtomicU64::new(epoch),
            live_object_count: AtomicU64::new(objects),
            live_blob_count: AtomicU64::new(blobs),
            live_free_bytes: AtomicU64::new(free),
            dirty: AtomicBool::new(false),
            state: SpinLock::new(SbManagerState::Mounted),
            mirror_offsets: offsets,
        }
    }
}

/// Superblock manager
pub struct SuperblockManager {
    inner: SuperblockInMemory,
    /// Commit counters
    pub total_commits: AtomicU64,
    pub failed_commits: AtomicU64,
    pub recovery_reads: AtomicU64,
}

impl SuperblockManager {
    /// Returns the disk size managed by this manager (bytes).
    pub fn disk_size(&self) -> u64 {
        let disk = self.inner.disk_copy.lock();
        disk.disk_size_bytes
    }
}

impl fmt::Debug for SuperblockManager {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "SuperblockManager {{ disk_size: {} }}", self.disk_size())
    }
}

impl SuperblockManager {
    // ── Initialization ────────────────────────────────────────────────

    /// Mounts an existing volume: reads and verifies the 3 mirrors, recovers the best one.
    ///
    /// BACKUP-02: selects the mirror with the highest epoch_current.
    pub fn mount<ReadFn>(disk_size: u64, read_fn: ReadFn) -> ExofsResult<Self>
    where
        ReadFn: Fn(DiskOffset, usize) -> ExofsResult<Vec<u8>>,
    {
        // RULE FS-MOUNT-01: refuse to mount on a disk that is too small.
        // A disk < MIN_DISK_SIZE cannot hold the superblock mirrors
        // + the minimum heap -> undefined behavior without this guard.
        if disk_size < MIN_DISK_SIZE {
            return Err(ExofsError::DiskTooSmall {
                actual: disk_size,
                minimum: MIN_DISK_SIZE,
            });
        }
        let offsets = Self::compute_mirror_offsets(disk_size);
        let best = Self::recover_best_mirror(&offsets, &read_fn)?;

        let mgr = SuperblockManager {
            inner: SuperblockInMemory::new(best, offsets),
            total_commits: AtomicU64::new(0),
            failed_commits: AtomicU64::new(0),
            recovery_reads: AtomicU64::new(1),
        };

        Ok(mgr)
    }

    /// Formats a new volume and writes the 3 initial mirrors.
    ///
    /// BACKUP-01: writes to all 3 mirrors at format time.
    pub fn format<WriteFn>(
        disk_size: u64,
        volume_name: &[u8],
        uuid: [u8; 16],
        created_at: u64,
        write_fn: WriteFn,
    ) -> ExofsResult<Self>
    where
        WriteFn: FnMut(DiskOffset, &[u8]) -> ExofsResult<usize>,
    {
        if disk_size < MIN_DISK_SIZE {
            return Err(ExofsError::DiskTooSmall {
                actual: disk_size,
                minimum: MIN_DISK_SIZE,
            });
        }

        let sb = ExoSuperblockDisk::new_volume(disk_size, volume_name, uuid, created_at);
        let offsets = Self::compute_mirror_offsets(disk_size);

        let mgr = SuperblockManager {
            inner: SuperblockInMemory::new(sb, offsets),
            total_commits: AtomicU64::new(0),
            failed_commits: AtomicU64::new(0),
            recovery_reads: AtomicU64::new(0),
        };

        mgr.commit_all_mirrors(write_fn)?;
        STORAGE_STATS.inc_sb_commit();

        Ok(mgr)
    }

    // ── Commit ────────────────────────────────────────────────────────

    /// Commits the superblock to all 3 mirrors (BACKUP-01).
    ///
    /// Increments epoch_current before each commit.
    /// WRITE-02: verifies bytes_written for each mirror.
    pub fn commit<WriteFn>(&self, now: u64, write_fn: WriteFn) -> ExofsResult<()>
    where
        WriteFn: FnMut(DiskOffset, &[u8]) -> ExofsResult<usize>,
    {
        // Update live fields before commit
        {
            let mut disk = self.inner.disk_copy.lock();
            let new_epoch = self.inner.epoch.fetch_add(1, Ordering::SeqCst) + 1;
            disk.epoch_current = new_epoch;
            disk.object_count = self.inner.live_object_count.load(Ordering::Relaxed);
            disk.blob_count = self.inner.live_blob_count.load(Ordering::Relaxed);
            disk.free_bytes = self.inner.live_free_bytes.load(Ordering::Relaxed);
            disk.last_commit_time = now;
            disk.finalize();
        }

        let result = self.commit_all_mirrors(write_fn);

        match &result {
            Ok(_) => {
                self.inner.dirty.store(false, Ordering::Release);
                self.total_commits.fetch_add(1, Ordering::Relaxed);
                STORAGE_STATS.inc_sb_commit();
            }
            Err(_) => {
                self.failed_commits.fetch_add(1, Ordering::Relaxed);
                STORAGE_STATS.inc_io_error();
            }
        }

        result
    }

    // ── Read and update live fields ───────────────────────────────────

    /// Increments the object count
    pub fn inc_object_count(&self) {
        self.inner.live_object_count.fetch_add(1, Ordering::Relaxed);
        self.inner.dirty.store(true, Ordering::Relaxed);
    }

    /// Decrements the object count
    pub fn dec_object_count(&self) {
        self.inner.live_object_count.fetch_sub(1, Ordering::Relaxed);
        self.inner.dirty.store(true, Ordering::Relaxed);
    }

    /// Increments the blob count
    pub fn inc_blob_count(&self) {
        self.inner.live_blob_count.fetch_add(1, Ordering::Relaxed);
        self.inner.dirty.store(true, Ordering::Relaxed);
    }

    /// Decrements free space (saturating at zero to avoid u64 wrap, AUDIT-FS6).
    pub fn sub_free_bytes(&self, n: u64) {
        let _ = self.inner.live_free_bytes.fetch_update(
            Ordering::Relaxed,
            Ordering::Relaxed,
            |val| Some(val.saturating_sub(n)),
        );
        self.inner.dirty.store(true, Ordering::Relaxed);
    }

    /// Adds free space (saturating to avoid wrap).
    pub fn add_free_bytes(&self, n: u64) {
        let _ = self.inner.live_free_bytes.fetch_update(
            Ordering::Relaxed,
            Ordering::Relaxed,
            |val| Some(val.saturating_add(n)),
        );
        self.inner.dirty.store(true, Ordering::Relaxed);
    }

    /// Returns the current epoch
    pub fn current_epoch(&self) -> EpochId {
        EpochId(self.inner.epoch.load(Ordering::Relaxed))
    }

    /// Returns true if a commit is needed
    pub fn is_dirty(&self) -> bool {
        self.inner.dirty.load(Ordering::Acquire)
    }

    /// Snapshot of current metadata
    pub fn snapshot(&self) -> SuperblockSnapshot {
        let disk = self.inner.disk_copy.lock();
        SuperblockSnapshot {
            epoch: self.inner.epoch.load(Ordering::Relaxed),
            object_count: self.inner.live_object_count.load(Ordering::Relaxed),
            blob_count: self.inner.live_blob_count.load(Ordering::Relaxed),
            free_bytes: self.inner.live_free_bytes.load(Ordering::Relaxed),
            disk_size: disk.disk_size_bytes,
            heap_start: disk.heap_start,
            heap_end: disk.heap_end,
            volume_name: disk.volume_name,
            uuid: disk.uuid,
            last_commit_time: disk.last_commit_time,
            total_commits: self.total_commits.load(Ordering::Relaxed),
        }
    }

    // ── Internals ─────────────────────────────────────────────────────

    fn commit_all_mirrors<WriteFn>(&self, mut write_fn: WriteFn) -> ExofsResult<()>
    where
        WriteFn: FnMut(DiskOffset, &[u8]) -> ExofsResult<usize>,
    {
        let disk = self.inner.disk_copy.lock();
        let bytes = disk.as_bytes();

        let mut any_ok = false;
        let mut last_err = ExofsError::ShortWrite;

        for (i, &off) in self.inner.mirror_offsets.iter().enumerate() {
            match write_fn(off, &bytes) {
                Ok(n) if n == SUPERBLOCK_DISK_SIZE => {
                    any_ok = true;
                }
                Ok(_) => {
                    STORAGE_STATS.inc_io_error();
                    last_err = ExofsError::ShortWrite;
                }
                Err(e) => {
                    STORAGE_STATS.inc_io_error();
                    last_err = e;
                    let _ = i;
                }
            }
        }

        if any_ok {
            Ok(())
        } else {
            Err(last_err)
        }
    }

    /// Reads and validates a mirror (HDR-03)
    fn read_mirror<ReadFn>(offset: DiskOffset, read_fn: &ReadFn) -> ExofsResult<ExoSuperblockDisk>
    where
        ReadFn: Fn(DiskOffset, usize) -> ExofsResult<Vec<u8>>,
    {
        let buf = read_fn(offset, SUPERBLOCK_DISK_SIZE)?;
        if buf.len() < SUPERBLOCK_DISK_SIZE {
            return Err(ExofsError::InvalidSize);
        }
        let sb = ExoSuperblockDisk::from_bytes(&buf)?;
        sb.verify()?;
        Ok(sb)
    }

    /// BACKUP-02: selects the mirror with the highest epoch_current
    fn recover_best_mirror<ReadFn>(
        offsets: &[DiskOffset; SB_MIRROR_COUNT],
        read_fn: &ReadFn,
    ) -> ExofsResult<ExoSuperblockDisk>
    where
        ReadFn: Fn(DiskOffset, usize) -> ExofsResult<Vec<u8>>,
    {
        let mut best: Option<ExoSuperblockDisk> = None;
        let mut best_epoch = 0u64;

        for &off in offsets.iter() {
            match Self::read_mirror(off, read_fn) {
                Ok(sb) => {
                    if sb.epoch_current > best_epoch {
                        best_epoch = sb.epoch_current;
                        best = Some(sb);
                    }
                }
                Err(_) => {
                    // Corrupted or missing mirror — continue
                    STORAGE_STATS.inc_io_error();
                }
            }
        }

        best.ok_or(ExofsError::InvalidState)
    }

    fn compute_mirror_offsets(disk_size: u64) -> [DiskOffset; SB_MIRROR_COUNT] {
        [
            DiskOffset(SB_PRIMARY_OFFSET),
            DiskOffset(SB_SECONDARY_OFFSET),
            DiskOffset(disk_size.saturating_sub(SB_TERTIARY_RELATIVE)),
        ]
    }
}

// ─────────────────────────────────────────────────────────────
// Readable snapshot
// ─────────────────────────────────────────────────────────────

/// Snapshot of superblock metadata (thread-safe, copyable)
#[derive(Debug, Clone)]
pub struct SuperblockSnapshot {
    pub epoch: u64,
    pub object_count: u64,
    pub blob_count: u64,
    pub free_bytes: u64,
    pub disk_size: u64,
    pub heap_start: u64,
    pub heap_end: u64,
    pub volume_name: [u8; VOLUME_NAME_LEN],
    pub uuid: [u8; 16],
    pub last_commit_time: u64,
    pub total_commits: u64,
}

impl SuperblockSnapshot {
    /// Usage percentage (0-100)
    pub fn usage_pct(&self) -> u64 {
        let total = self.heap_end.saturating_sub(self.heap_start);
        if total == 0 {
            return 0;
        }
        let used = total.saturating_sub(self.free_bytes);
        used.saturating_mul(100) / total
    }

    /// Number of free blocks
    pub fn free_blocks(&self) -> u64 {
        self.free_bytes / BLOCK_SIZE as u64
    }

    /// True if space is nearly full (>90%)
    pub fn is_nearly_full(&self) -> bool {
        self.usage_pct() >= 90
    }
}

// ─────────────────────────────────────────────────────────────
// Utilities
// ─────────────────────────────────────────────────────────────

/// Verifies that a buffer contains a valid superblock (HDR-03)
pub fn verify_superblock_bytes(buf: &[u8]) -> ExofsResult<ExoSuperblockDisk> {
    let sb = ExoSuperblockDisk::from_bytes(buf)?;
    sb.verify()?;
    Ok(sb)
}

/// Computes the 3 mirror offsets for a given disk size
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

    /// FIX-F1: the wrapped volume key survives superblock serialization,
    /// the checksum remains valid (the key is in the checksummed `_pad1` area),
    /// and it unwraps with the correct passphrase only.
    #[test]
    fn encrypted_volume_key_storage_roundtrip() {
        use crate::fs::exofs::crypto::at_rest::{unwrap_volume_key, wrap_volume_key, KekSource};
        let vk = [0x5Au8; 32];
        let wrapped = wrap_volume_key(&vk, KekSource::Passphrase, b"boot-pw").test_unwrap();

        let mut sb = ExoSuperblockDisk::new_volume(TEST_DISK, b"Enc", [0u8; 16], 0);
        assert!(!sb.is_encrypted());
        sb.set_wrapped_volume_key(&wrapped);
        sb.finalize();

        // Persistence: serialize then deserialize.
        let bytes = sb.as_bytes();
        let sb2 = ExoSuperblockDisk::from_bytes(&bytes).test_unwrap();
        sb2.verify().test_unwrap(); // checksum + flags OK despite wrapped key
        assert!(sb2.is_encrypted());

        // The re-read wrapped key unwraps with the right passphrase -> original VK.
        let w = sb2.wrapped_volume_key().expect("clé wrappée présente");
        let got = unwrap_volume_key(&w, b"boot-pw").test_unwrap();
        assert_eq!(got, vk);
        // Wrong passphrase -> failure.
        assert!(unwrap_volume_key(&w, b"wrong").is_err());
    }

    #[test]
    fn format_and_mount_roundtrip() {
        let mut disk = make_disk(TEST_DISK as usize);

        let _mgr =
            SuperblockManager::format(TEST_DISK, b"RoundtripVol", [0xAB; 16], 999, |off, buf| {
                let s = off.0 as usize;
                if s + buf.len() <= disk.len() {
                    disk[s..s + buf.len()].copy_from_slice(buf);
                }
                Ok(buf.len())
            })
            .test_unwrap();

        let mgr2 = SuperblockManager::mount(TEST_DISK, |off, sz| {
            let s = off.0 as usize;
            let e = (s + sz).min(disk.len());
            let mut v = vec![0u8; sz];
            let avail = e - s;
            v[..avail].copy_from_slice(&disk[s..e]);
            Ok(v)
        })
        .test_unwrap();

        let snap = mgr2.snapshot();
        assert_eq!(snap.disk_size, TEST_DISK);
    }

    #[test]
    fn commit_increments_epoch() {
        let mut disk = make_disk(TEST_DISK as usize);

        let mgr = SuperblockManager::format(TEST_DISK, b"Epoch", [0u8; 16], 0, |off, buf| {
            let s = off.0 as usize;
            if s + buf.len() <= disk.len() {
                disk[s..s + buf.len()].copy_from_slice(buf);
            }
            Ok(buf.len())
        })
        .test_unwrap();

        let ep1 = mgr.current_epoch().0;
        mgr.commit(1000, |off, buf| {
            let s = off.0 as usize;
            if s + buf.len() <= disk.len() {
                disk[s..s + buf.len()].copy_from_slice(buf);
            }
            Ok(buf.len())
        })
        .test_unwrap();
        let ep2 = mgr.current_epoch().0;
        assert!(ep2 > ep1);
    }

    #[test]
    fn recovery_picks_highest_epoch() {
        let mut disk = make_disk(TEST_DISK as usize);
        let offsets = superblock_mirror_offsets(TEST_DISK);

        // Write two identical mirrors
        let sb = ExoSuperblockDisk::new_volume(TEST_DISK, b"Recovery", [0u8; 16], 0);
        let bytes = sb.as_bytes();
        for off in &offsets[..2] {
            let s = off.0 as usize;
            disk[s..s + SUPERBLOCK_DISK_SIZE].copy_from_slice(&bytes);
        }

        // Write a tertiary mirror with a higher epoch
        let mut sb_newer = sb;
        sb_newer.epoch_current = 999;
        sb_newer.finalize();
        let s = offsets[2].0 as usize;
        disk[s..s + SUPERBLOCK_DISK_SIZE].copy_from_slice(&sb_newer.as_bytes());

        let mgr = SuperblockManager::mount(TEST_DISK, |off, sz| {
            let s = off.0 as usize;
            let e = (s + sz).min(disk.len());
            let mut v = vec![0u8; sz];
            v[..e - s].copy_from_slice(&disk[s..e]);
            Ok(v)
        })
        .test_unwrap();

        assert_eq!(mgr.current_epoch().0, 999);
    }

    #[test]
    fn three_mirrors_written_on_commit() {
        let mut disk = make_disk(TEST_DISK as usize);
        let mut write_calls = 0u32;

        let _mgr = SuperblockManager::format(TEST_DISK, b"Mirrors", [0u8; 16], 0, |off, buf| {
            write_calls += 1;
            let s = off.0 as usize;
            if s + buf.len() <= disk.len() {
                disk[s..s + buf.len()].copy_from_slice(buf);
            }
            Ok(buf.len())
        })
        .test_unwrap();

        // Format must write exactly 3 mirrors
        assert_eq!(write_calls, SB_MIRROR_COUNT as u32);
    }

    #[test]
    fn snapshot_usage_pct() {
        let sb = ExoSuperblockDisk::new_volume(TEST_DISK, b"Usage", [0u8; 16], 0);
        let snap = SuperblockSnapshot {
            epoch: 1,
            object_count: 0,
            blob_count: 0,
            free_bytes: sb.free_bytes / 2, // 50% used
            disk_size: sb.disk_size_bytes,
            heap_start: sb.heap_start,
            heap_end: sb.heap_end,
            volume_name: sb.volume_name,
            uuid: sb.uuid,
            last_commit_time: 0,
            total_commits: 0,
        };
        assert!(snap.usage_pct() > 40);
        assert!(!snap.is_nearly_full());
    }

    #[test]
    fn min_disk_size_enforced() {
        let r =
            SuperblockManager::format(MIN_DISK_SIZE - 1, b"TooSmall", [0u8; 16], 0, |_, _| Ok(0));
        assert!(matches!(r, Err(ExofsError::DiskTooSmall { .. })));
    }
}
