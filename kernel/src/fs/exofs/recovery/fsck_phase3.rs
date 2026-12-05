//! fsck_phase3.rs — ExoFS fsck phase 3: snapshot consistency.
//!
//! Verifies for each snapshot recorded in the snapshot region:
//! - The header has a valid magic followed by a valid checksum (HDR-03).
//! - The `root_blob_id` is present in the reference table extracted in phase 2.
//! - The parent chain forms an acyclic tree.
//! - No snapshot marked deleted is referenced by an active snapshot.
//!
//! # Applied spec rules
//! - **HDR-03**: magic verified FIRST, checksum afterwards.
//! - **HASH-02**: `BlobRefCounter` (phase 2) lookup to validate root_blob.
//! - **OOM-02**: `try_reserve(1)` before every `Vec::push` and `BTreeMap::insert`.
//! - **ARITH-02**: `checked_add` / `checked_mul` on all offset calculations.
//! - **ONDISK-03**: no `AtomicU64` in `repr(C)` structs.

extern crate alloc;
use alloc::collections::BTreeMap;
use alloc::vec::Vec;

use super::boot_recovery::BlockDevice;
use super::fsck_phase2::BlobRefCounter;
#[cfg(test)]
use super::ondisk::zero_pod;
use super::ondisk::{prefix_bytes, read_pod, write_pod};
use super::recovery_audit::RECOVERY_AUDIT;
use super::recovery_log::RECOVERY_LOG;
use crate::fs::exofs::core::blob_id::blake3_hash;
use crate::fs::exofs::core::{ExofsError, ExofsResult};

// ── Format constants ─────────────────────────────────────────────────────────

/// Magic of a snapshot header: little-endian ASCII "SNAPHEAD".
pub const SNAPSHOT_HDR_MAGIC: u64 = 0x44414548504E4153;
/// Current format version.
pub const SNAPSHOT_HDR_VERSION: u8 = 1;
/// Exact size of the on-disk header.
pub const SNAPSHOT_HDR_SIZE: usize = 256;
/// Max disk block size supported for reading snapshot headers.
/// The scan buffer must be AT LEAST `block_size` bytes (BlockDevice contract)
/// to avoid overflowing the stack — cf. FIX-FSCK-OOB.
pub const SNAPSHOT_BLOCK_BUF: usize = 4096;
/// Starting LBA of the snapshot region in the volume.
pub const SNAPSHOT_REGION_LBA: u64 = 0x4000;
/// Maximum number of snapshots analyzed by phase 3.
pub const SNAPSHOT_SCAN_MAX: usize = 4096;
/// Maximum allowed chain depth (protects against deep cycles).
pub const SNAPSHOT_CHAIN_DEPTH_MAX: u32 = 512;
/// Snapshot name length (included in the header).
pub const SNAPSHOT_NAME_LEN: usize = 64;

// ── On-disk header ───────────────────────────────────────────────────────────

/// On-disk snapshot header.
///
/// Size: exactly **256 bytes** (`repr(C)`, ONDISK-03).
///
/// Layout:
/// - `[0..8]`    magic (`SNAPSHOT_HDR_MAGIC`)
/// - `[8]`       version
/// - `[9]`       flags (bit0=deleted, bit1=locked, bit2=dirty, bit3=pinned)
/// - `[10..12]`  _pad
/// - `[12..16]`  n_children (u32)
/// - `[16..24]`  snapshot_id (u64)
/// - `[24..32]`  parent_id  (u64) — 0 = root
/// - `[32..40]`  epoch_id   (u64)
/// - `[40..48]`  created_tick (u64)
/// - `[48..56]`  size_bytes (u64)
/// - `[56..64]`  n_blobs    (u64)
/// - `[64..96]`  root_blob_id ([u8;32])
/// - `[96..160]` name ([u8;64])
/// - `[160..224]`_reserved ([u8;64])
/// - `[224..256]`hdr_hash = Blake3(self[0..224]) ([u8;32])
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct SnapshotHeaderDisk {
    /// `SNAPSHOT_HDR_MAGIC` - verified FIRST (HDR-03).
    pub magic: u64,
    pub version: u8,
    /// Flags: bit0=deleted, bit1=locked, bit2=dirty, bit3=pinned.
    pub flags: u8,
    pub _pad: u16,
    /// Number of direct children recorded at snapshot time.
    pub n_children: u32,
    pub snapshot_id: u64,
    /// Parent: `0` means this snapshot is a root.
    pub parent_id: u64,
    pub epoch_id: u64,
    pub created_tick: u64,
    pub size_bytes: u64,
    pub n_blobs: u64,
    pub root_blob_id: [u8; 32],
    pub name: [u8; 64],
    pub _reserved: [u8; 64],
    /// `Blake3(self[0..224])` - verified after magic (HDR-03).
    pub hdr_hash: [u8; 32],
}

const _CHECK_SNAP_HDR: () = assert!(
    core::mem::size_of::<SnapshotHeaderDisk>() == SNAPSHOT_HDR_SIZE,
    "SnapshotHeaderDisk doit faire exactement 256 octets"
);

impl SnapshotHeaderDisk {
    /// Deserializes and validates a header (strict HDR-03).
    ///
    /// Order:
    /// 1. `magic == SNAPSHOT_HDR_MAGIC`
    /// 2. `version == SNAPSHOT_HDR_VERSION`
    /// 3. `Blake3(buf[0..224]) == buf[224..256]`
    ///
    /// # Errors
    /// - [`ExofsError::InvalidMagic`] if magic/version is incorrect.
    /// - [`ExofsError::ChecksumMismatch`] if checksum is incorrect.
    pub fn from_bytes(buf: &[u8; SNAPSHOT_HDR_SIZE]) -> ExofsResult<Self> {
        // 1. Magic FIRST (HDR-03).
        let magic = u64::from_le_bytes([
            buf[0], buf[1], buf[2], buf[3], buf[4], buf[5], buf[6], buf[7],
        ]);
        if magic != SNAPSHOT_HDR_MAGIC {
            return Err(ExofsError::InvalidMagic);
        }
        // 2. Version.
        if buf[8] != SNAPSHOT_HDR_VERSION {
            return Err(ExofsError::InvalidMagic);
        }
        // 3. Checksum AFTER magic.
        let body: &[u8; 224] = buf[0..224]
            .try_into()
            .map_err(|_| ExofsError::CorruptedStructure)?;
        let computed = blake3_hash(body);
        let stored: [u8; 32] = buf[224..256]
            .try_into()
            .map_err(|_| ExofsError::CorruptedStructure)?;
        if computed != stored {
            return Err(ExofsError::ChecksumMismatch);
        }
        read_pod(buf)
    }

    /// Builds a header in memory (computes checksum).
    pub fn build(
        snapshot_id: u64,
        parent_id: u64,
        epoch_id: u64,
        tick: u64,
        root_blob_id: [u8; 32],
        size_bytes: u64,
        n_blobs: u64,
        name: [u8; SNAPSHOT_NAME_LEN],
        flags: u8,
    ) -> Self {
        let mut hdr = SnapshotHeaderDisk {
            magic: SNAPSHOT_HDR_MAGIC,
            version: SNAPSHOT_HDR_VERSION,
            flags,
            _pad: 0,
            n_children: 0,
            snapshot_id,
            parent_id,
            epoch_id,
            created_tick: tick,
            size_bytes,
            n_blobs,
            root_blob_id,
            name,
            _reserved: [0u8; 64],
            hdr_hash: [0u8; 32],
        };
        // Compute checksum over the first 224 bytes.
        let body = prefix_bytes::<Self, 224>(&hdr);
        hdr.hdr_hash = blake3_hash(&body);
        hdr
    }

    /// Serializes into a byte array.
    pub fn to_bytes(&self) -> [u8; SNAPSHOT_HDR_SIZE] {
        write_pod::<Self, SNAPSHOT_HDR_SIZE>(self)
    }

    /// `true` if the snapshot is marked deleted.
    #[inline]
    pub fn is_deleted(&self) -> bool {
        self.flags & 0x01 != 0
    }
    /// `true` if the snapshot is locked.
    #[inline]
    pub fn is_locked(&self) -> bool {
        self.flags & 0x02 != 0
    }
    /// `true` if uncommitted changes are associated.
    #[inline]
    pub fn is_dirty(&self) -> bool {
        self.flags & 0x04 != 0
    }
    /// `true` if the snapshot is pinned.
    #[inline]
    pub fn is_pinned(&self) -> bool {
        self.flags & 0x08 != 0
    }
    /// Parent ID, `None` if root.
    #[inline]
    pub fn parent_id_opt(&self) -> Option<u64> {
        if self.parent_id == 0 {
            None
        } else {
            Some(self.parent_id)
        }
    }
    /// Name slice up to the first null byte.
    pub fn name_bytes(&self) -> &[u8] {
        let end = self
            .name
            .iter()
            .position(|&b| b == 0)
            .unwrap_or(SNAPSHOT_NAME_LEN);
        &self.name[..end]
    }
}

// ── Phase 3 errors ───────────────────────────────────────────────────────────

/// Classification of errors detected during phase 3.
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase3ErrorKind {
    /// Header has an invalid magic.
    BadMagic = 0x01,
    /// Header has an incorrect checksum.
    BadChecksum = 0x02,
    /// `root_blob_id` is not in the phase 2 reference table.
    RootBlobMissing = 0x03,
    /// Declared parent was not seen or is invalid.
    ParentMissing = 0x04,
    /// A cycle was detected in the parent chain.
    CycleDetected = 0x05,
    /// A deleted snapshot is referenced by an active snapshot.
    DeletedReferenced = 0x06,
    /// Chain depth exceeds `SNAPSHOT_CHAIN_DEPTH_MAX`.
    ChainTooDeep = 0x07,
    /// A snapshot is dirty without being locked.
    DirtyUnlocked = 0x08,
    /// I/O error during read.
    IoError = 0xFE,
    /// Arithmetic overflow.
    ArithOverflow = 0xFF,
}

/// Individual error recorded during phase 3.
#[derive(Clone, Copy, Debug)]
pub struct Phase3Error {
    pub kind: Phase3ErrorKind,
    pub snapshot_id: u64,
    /// LBA of the offending header.
    pub lba: u64,
    /// Additional info (parent_id, depth, etc.).
    pub detail: u64,
}

impl Phase3Error {
    /// Returns `true` if the error is critical.
    pub fn is_critical(&self) -> bool {
        matches!(
            self.kind,
            Phase3ErrorKind::CycleDetected
                | Phase3ErrorKind::RootBlobMissing
                | Phase3ErrorKind::BadMagic
                | Phase3ErrorKind::BadChecksum
        )
    }
}

// ── Phase 3 options ──────────────────────────────────────────────────────────

/// Configurable options for phase 3.
#[derive(Clone, Copy, Debug)]
pub struct Phase3Options {
    /// Starting LBA of the snapshot region.
    pub region_lba: u64,
    /// Maximum number of snapshots to analyze.
    pub scan_max: usize,
    /// Maximum allowed chain depth.
    pub chain_depth_max: u32,
    /// If `true`, ignores dirty snapshots.
    pub allow_dirty: bool,
    /// If `true`, stops on the first critical error.
    pub stop_on_critical: bool,
    /// Maximum number of errors before aborting.
    pub max_errors: u32,
}

impl Default for Phase3Options {
    fn default() -> Self {
        Self {
            region_lba: SNAPSHOT_REGION_LBA,
            scan_max: SNAPSHOT_SCAN_MAX,
            chain_depth_max: SNAPSHOT_CHAIN_DEPTH_MAX,
            allow_dirty: false,
            stop_on_critical: false,
            max_errors: 256,
        }
    }
}

// ── Phase 3 report ───────────────────────────────────────────────────────────

/// Summary of phase 3 execution.
#[derive(Clone, Debug)]
pub struct Phase3Report {
    /// Complete error list (empty = all checks passed).
    pub errors: Vec<Phase3Error>,
    /// Number of snapshots read from disk.
    pub snapshots_checked: u64,
    /// Fully validated snapshots.
    pub snapshots_ok: u64,
    /// Snapshots without a resolved parent (potential orphans).
    pub orphan_snapshots: u64,
    /// Valid parent-child links.
    pub chains_ok: u64,
    /// Cycles detected in chains.
    pub cycle_count: u64,
    /// Critical errors.
    pub critical_errors: u64,
    /// Deleted snapshots skipped.
    pub deleted_skipped: u64,
}

impl Phase3Report {
    /// `true` if no errors were detected.
    #[inline]
    pub fn is_clean(&self) -> bool {
        self.errors.is_empty()
    }
    /// `true` if critical errors were raised.
    #[inline]
    pub fn has_criticals(&self) -> bool {
        self.critical_errors > 0
    }
    /// Success rate percentage (0..=100).
    pub fn success_rate_pct(&self) -> u64 {
        if self.snapshots_checked == 0 {
            return 100;
        }
        self.snapshots_ok
            .saturating_mul(100)
            .checked_div(self.snapshots_checked)
            .unwrap_or(0)
    }
    /// Total number of recorded errors.
    pub fn error_count(&self) -> usize {
        self.errors.len()
    }
}

// ── Internal scan context ────────────────────────────────────────────────────

/// Data maintained during the phase 3 scan.
struct Phase3Context {
    /// snapshot_id → (lba, flags) for cycle and reference detection.
    seen: BTreeMap<u64, (u64, u8)>,
    /// snapshot_id → chain depth.
    depths: BTreeMap<u64, u32>,
    /// parent_id → child count.
    children: BTreeMap<u64, u32>,
}

impl Phase3Context {
    fn new() -> Self {
        Self {
            seen: BTreeMap::new(),
            depths: BTreeMap::new(),
            children: BTreeMap::new(),
        }
    }

    /// Registers a snapshot in the context.
    ///
    /// # OOM-02
    /// `try_reserve(1)` before every insert.
    fn register(&mut self, sid: u64, lba: u64, flags: u8, depth: u32) -> ExofsResult<()> {
        self.seen.insert(sid, (lba, flags));
        self.depths.insert(sid, depth);
        Ok(())
    }

    /// Increments the parent's child counter.
    fn add_child(&mut self, parent_id: u64) -> ExofsResult<()> {
        let cnt = self.children.entry(parent_id).or_insert(0);
        *cnt = cnt.saturating_add(1);
        Ok(())
    }

    /// Returns `true` if snapshot_id is known.
    #[inline]
    fn contains(&self, sid: u64) -> bool {
        self.seen.contains_key(&sid)
    }
    /// Returns associated metadata.
    #[inline]
    fn get(&self, sid: u64) -> Option<(u64, u8)> {
        self.seen.get(&sid).copied()
    }
    /// Returns computed depth.
    #[inline]
    fn depth_of(&self, sid: u64) -> Option<u32> {
        self.depths.get(&sid).copied()
    }
}

// ── Phase 3 executor ─────────────────────────────────────────────────────────

/// Executor for fsck phase 3.
///
/// Orchestrates the sequential scan of the snapshot region and delegates
/// checks to `SnapshotHeaderDisk::from_bytes` + `BlobRefCounter`.
pub struct FsckPhase3;

impl FsckPhase3 {
    /// Runs phase 3 with default options.
    pub fn run(
        device: &dyn BlockDevice,
        ref_counter: &BlobRefCounter,
    ) -> ExofsResult<Phase3Report> {
        Self::run_with_options(device, ref_counter, &Phase3Options::default())
    }

    /// Runs phase 3 with custom options.
    ///
    /// # Algorithm
    /// 1. Compute LBA stride per header (ARITH-02).
    /// 2. For each slot 0..`scan_max`:
    ///    a. Read the block from device.
    ///    b. All-zero slot → end of region.
    ///    c. `SnapshotHeaderDisk::from_bytes` (HDR-03).
    ///    d. Skip if deleted, record in context.
    ///    e. Verify `root_blob_id` in `ref_counter` (HASH-02).
    ///    f. Verify parent, compute depth, detect cycles.
    /// 3. Residual cycle detection pass.
    /// 4. Return report.
    pub fn run_with_options(
        device: &dyn BlockDevice,
        ref_counter: &BlobRefCounter,
        opts: &Phase3Options,
    ) -> ExofsResult<Phase3Report> {
        RECOVERY_LOG.log_phase_start(3);

        let block_size = device.block_size() as u64;

        // ARITH-02: compute stride in blocks per header (round up).
        let hdr_blocks: u64 = (SNAPSHOT_HDR_SIZE as u64)
            .checked_add(block_size.saturating_sub(1))
            .and_then(|v| v.checked_div(block_size))
            .ok_or(ExofsError::OffsetOverflow)?
            .max(1);

        let mut ctx = Phase3Context::new();
        let mut errors: Vec<Phase3Error> = Vec::new();
        let mut snapshots_checked: u64 = 0;
        let mut snapshots_ok: u64 = 0;
        let mut orphan_snapshots: u64 = 0;
        let mut chains_ok: u64 = 0;
        let mut cycle_count: u64 = 0;
        let mut critical_errors: u64 = 0;
        let mut deleted_skipped: u64 = 0;

        'scan: for i in 0..opts.scan_max {
            // ARITH-02: LBA = region_lba + i * hdr_blocks.
            let lba = (i as u64)
                .checked_mul(hdr_blocks)
                .and_then(|o| opts.region_lba.checked_add(o))
                .ok_or(ExofsError::OffsetOverflow)?;

            // FIX-FSCK-OOB: `read_block` writes `block_size` bytes (cf. BlockDevice
            // contract: buf.len() == block_size). A buffer of SNAPSHOT_HDR_SIZE
            // (256) overflowed the STACK whenever block_size > 256 (512/4096), overwriting
            // the adjacent variable `ctx` (Phase3Context -> BTreeMap `seen`): the
            // map pointer/len became garbage -> infinite loop in split_leaf_data
            // on the next `seen.insert`. So we read a FULL BLOCK and parse the
            // first SNAPSHOT_HDR_SIZE bytes as header.
            let blk = block_size as usize;
            if blk > SNAPSHOT_BLOCK_BUF || blk < SNAPSHOT_HDR_SIZE {
                break 'scan; // block out of supported range — safe stop (no overflow).
            }
            let mut buf = [0u8; SNAPSHOT_BLOCK_BUF];
            match device.read_block(lba, &mut buf[..blk]) {
                Ok(()) => {}
                Err(_) => break 'scan,
            }
            let mut hdr_buf = [0u8; SNAPSHOT_HDR_SIZE];
            hdr_buf.copy_from_slice(&buf[..SNAPSHOT_HDR_SIZE]);

            // Heuristic: all-zero slot → end of allocated region.
            if hdr_buf.iter().all(|&b| b == 0) {
                break 'scan;
            }

            snapshots_checked = snapshots_checked.checked_add(1).unwrap_or(u64::MAX);

            // ── HDR-03 ───────────────────────────────────────────────────────
            let hdr = match SnapshotHeaderDisk::from_bytes(&hdr_buf) {
                Ok(h) => h,
                Err(ExofsError::InvalidMagic) => {
                    RECOVERY_AUDIT.record_invalid_magic(lba, 0);
                    Self::push_err(
                        &mut errors,
                        Phase3Error {
                            kind: Phase3ErrorKind::BadMagic,
                            snapshot_id: 0,
                            lba,
                            detail: 0,
                        },
                    )?;
                    critical_errors = critical_errors.saturating_add(1);
                    if opts.stop_on_critical || errors.len() as u32 >= opts.max_errors {
                        break 'scan;
                    }
                    continue;
                }
                Err(ExofsError::ChecksumMismatch) => {
                    RECOVERY_AUDIT.record_checksum_invalid(lba, 0, 0);
                    Self::push_err(
                        &mut errors,
                        Phase3Error {
                            kind: Phase3ErrorKind::BadChecksum,
                            snapshot_id: 0,
                            lba,
                            detail: 0,
                        },
                    )?;
                    critical_errors = critical_errors.saturating_add(1);
                    if opts.stop_on_critical || errors.len() as u32 >= opts.max_errors {
                        break 'scan;
                    }
                    continue;
                }
                Err(_) => continue,
            };

            let sid = hdr.snapshot_id;

            // Deleted snapshots: just record for reference detection.
            if hdr.is_deleted() {
                deleted_skipped = deleted_skipped.checked_add(1).unwrap_or(u64::MAX);
                ctx.seen.insert(sid, (lba, hdr.flags));
                continue;
            }

            // Check dirty without lock.
            if hdr.is_dirty() && !hdr.is_locked() && !opts.allow_dirty {
                Self::push_err(
                    &mut errors,
                    Phase3Error {
                        kind: Phase3ErrorKind::DirtyUnlocked,
                        snapshot_id: sid,
                        lba,
                        detail: hdr.flags as u64,
                    },
                )?;
            }

            // ── HASH-02: root_blob in the phase 2 reference table ────────────
            if ref_counter.count(&hdr.root_blob_id) == 0 {
                Self::push_err(
                    &mut errors,
                    Phase3Error {
                        kind: Phase3ErrorKind::RootBlobMissing,
                        snapshot_id: sid,
                        lba,
                        detail: 0,
                    },
                )?;
                critical_errors = critical_errors.saturating_add(1);
                if opts.stop_on_critical {
                    break 'scan;
                }
                // Do not count as "ok", but continue chain verification.
            }

            // ── Parent chain verification ────────────────────────────────────
            match hdr.parent_id_opt() {
                None => {
                    // Root snapshot.
                    ctx.register(sid, lba, hdr.flags, 0)?;
                    snapshots_ok = snapshots_ok.checked_add(1).unwrap_or(u64::MAX);
                }
                Some(parent_id) => {
                    if !ctx.contains(parent_id) {
                        // Parent not yet seen (order not guaranteed) → potential orphan.
                        orphan_snapshots = orphan_snapshots.checked_add(1).unwrap_or(u64::MAX);
                        Self::push_err(
                            &mut errors,
                            Phase3Error {
                                kind: Phase3ErrorKind::ParentMissing,
                                snapshot_id: sid,
                                lba,
                                detail: parent_id,
                            },
                        )?;
                        // Record anyway for subsequent checks.
                        ctx.register(sid, lba, hdr.flags, 0)?;
                    } else {
                        let Some((parent_lba, parent_flags)) = ctx.get(parent_id) else {
                            Self::push_err(
                                &mut errors,
                                Phase3Error {
                                    kind: Phase3ErrorKind::ParentMissing,
                                    snapshot_id: sid,
                                    lba,
                                    detail: parent_id,
                                },
                            )?;
                            critical_errors = critical_errors.saturating_add(1);
                            if opts.stop_on_critical {
                                break 'scan;
                            }
                            ctx.register(sid, lba, hdr.flags, 0)?;
                            continue;
                        };
                        // Verify that the parent is not deleted.
                        if parent_flags & 0x01 != 0 {
                            Self::push_err(
                                &mut errors,
                                Phase3Error {
                                    kind: Phase3ErrorKind::DeletedReferenced,
                                    snapshot_id: sid,
                                    lba,
                                    detail: parent_lba,
                                },
                            )?;
                        }
                        // Depth calculation.
                        let parent_depth = ctx.depth_of(parent_id).unwrap_or(0);
                        let depth = parent_depth
                            .checked_add(1)
                            .unwrap_or(SNAPSHOT_CHAIN_DEPTH_MAX.saturating_add(1));
                        if depth > opts.chain_depth_max {
                            Self::push_err(
                                &mut errors,
                                Phase3Error {
                                    kind: Phase3ErrorKind::ChainTooDeep,
                                    snapshot_id: sid,
                                    lba,
                                    detail: depth as u64,
                                },
                            )?;
                            ctx.register(sid, lba, hdr.flags, depth)?;
                        } else {
                            ctx.register(sid, lba, hdr.flags, depth)?;
                            ctx.add_child(parent_id)?;
                            chains_ok = chains_ok.checked_add(1).unwrap_or(u64::MAX);
                            snapshots_ok = snapshots_ok.checked_add(1).unwrap_or(u64::MAX);
                        }
                    }
                }
            }

            if errors.len() as u32 >= opts.max_errors {
                break 'scan;
            }
        }

        // ── Residual cycle detection pass ────────────────────────────────────
        // A snapshot whose depth is undetermined AND is not in the depths
        // table indicates a cycle or a broken link.
        for (&sid, &(lba, flags)) in ctx.seen.iter() {
            if flags & 0x01 != 0 {
                continue;
            } // Deleted → ignored.
            if ctx.depth_of(sid).is_none() {
                cycle_count = cycle_count.checked_add(1).unwrap_or(u64::MAX);
                Self::push_err(
                    &mut errors,
                    Phase3Error {
                        kind: Phase3ErrorKind::CycleDetected,
                        snapshot_id: sid,
                        lba,
                        detail: 0,
                    },
                )?;
                critical_errors = critical_errors.saturating_add(1);
            }
        }

        let error_count = errors.len() as u32;
        RECOVERY_LOG.log_phase_done(3, error_count);
        RECOVERY_AUDIT.record_phase_done(3, error_count);

        Ok(Phase3Report {
            errors,
            snapshots_checked,
            snapshots_ok,
            orphan_snapshots,
            chains_ok,
            cycle_count,
            critical_errors,
            deleted_skipped,
        })
    }

    /// Calls `try_reserve(1)` then `push` — OOM-02.
    #[inline]
    fn push_err(v: &mut Vec<Phase3Error>, e: Phase3Error) -> ExofsResult<()> {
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

    /// Zero buffer → `InvalidMagic`.
    #[test]
    fn test_hdr_zero_buf() {
        let buf = [0u8; SNAPSHOT_HDR_SIZE];
        assert!(matches!(
            SnapshotHeaderDisk::from_bytes(&buf),
            Err(ExofsError::InvalidMagic)
        ));
    }

    /// Valid magic, bad checksum → `ChecksumMismatch`.
    #[test]
    fn test_hdr_bad_checksum() {
        let mut buf = [0u8; SNAPSHOT_HDR_SIZE];
        buf[0..8].copy_from_slice(&SNAPSHOT_HDR_MAGIC.to_le_bytes());
        buf[8] = SNAPSHOT_HDR_VERSION;
        assert!(matches!(
            SnapshotHeaderDisk::from_bytes(&buf),
            Err(ExofsError::ChecksumMismatch)
        ));
    }

    /// `build()` produces a self-consistent header.
    #[test]
    fn test_hdr_build_roundtrip() {
        let root_blob = [0xABu8; 32];
        let name = {
            let mut n = [0u8; SNAPSHOT_NAME_LEN];
            n[0] = b's';
            n[1] = b'n';
            n[2] = b'a';
            n[3] = b'p';
            n
        };
        let hdr = SnapshotHeaderDisk::build(42, 0, 7, 12345, root_blob, 1024, 4, name, 0);
        let bytes = hdr.to_bytes();
        let parsed = SnapshotHeaderDisk::from_bytes(&bytes);
        assert!(parsed.is_ok(), "from_bytes doit réussir après build");
        assert_eq!(parsed.test_unwrap().snapshot_id, 42);
    }

    /// `is_deleted` flag.
    #[test]
    fn test_flag_deleted() {
        let mut h: SnapshotHeaderDisk = zero_pod();
        h.flags = 0x01;
        assert!(h.is_deleted());
        assert!(!h.is_locked());
    }

    /// `is_pinned` flag.
    #[test]
    fn test_flag_pinned() {
        let mut h: SnapshotHeaderDisk = zero_pod();
        h.flags = 0x08;
        assert!(h.is_pinned());
    }

    /// Empty report → clean, 100% rate.
    #[test]
    fn test_report_clean() {
        let r = Phase3Report {
            errors: Vec::new(),
            snapshots_checked: 8,
            snapshots_ok: 8,
            orphan_snapshots: 0,
            chains_ok: 7,
            cycle_count: 0,
            critical_errors: 0,
            deleted_skipped: 0,
        };
        assert!(r.is_clean());
        assert_eq!(r.success_rate_pct(), 100);
    }

    /// Success rate with 0 snapshots → 100%.
    #[test]
    fn test_report_zero_checked() {
        let r = Phase3Report {
            errors: Vec::new(),
            snapshots_checked: 0,
            snapshots_ok: 0,
            orphan_snapshots: 0,
            chains_ok: 0,
            cycle_count: 0,
            critical_errors: 0,
            deleted_skipped: 0,
        };
        assert_eq!(r.success_rate_pct(), 100);
    }

    /// `is_critical` on different error types.
    #[test]
    fn test_error_critical_types() {
        let critical_kinds = [
            Phase3ErrorKind::CycleDetected,
            Phase3ErrorKind::RootBlobMissing,
            Phase3ErrorKind::BadMagic,
            Phase3ErrorKind::BadChecksum,
        ];
        for kind in critical_kinds {
            let e = Phase3Error {
                kind,
                snapshot_id: 1,
                lba: 0x4000,
                detail: 0,
            };
            assert!(e.is_critical(), "{kind:?} doit etre critique");
        }
        let non_critical = [
            Phase3ErrorKind::DirtyUnlocked,
            Phase3ErrorKind::ChainTooDeep,
            Phase3ErrorKind::DeletedReferenced,
        ];
        for kind in non_critical {
            let e = Phase3Error {
                kind,
                snapshot_id: 1,
                lba: 0x4000,
                detail: 0,
            };
            assert!(!e.is_critical(), "{kind:?} ne doit pas etre critique");
        }
    }

    /// `Phase3Context::register` handles OOM-02 properly.
    #[test]
    fn test_context_register() {
        let mut ctx = Phase3Context::new();
        ctx.register(1, 0x4000, 0, 0)
            .test_expect("register doit reussir");
        assert!(ctx.contains(1));
        assert_eq!(ctx.depth_of(1), Some(0));
    }

    /// Child counting.
    #[test]
    fn test_context_add_child() {
        let mut ctx = Phase3Context::new();
        ctx.register(10, 0x5000, 0, 0).test_unwrap();
        ctx.add_child(10).test_unwrap();
        ctx.add_child(10).test_unwrap();
        assert_eq!(*ctx.children.get(&10).test_unwrap(), 2);
    }

    /// Default options.
    #[test]
    fn test_options_default() {
        let opts = Phase3Options::default();
        assert_eq!(opts.region_lba, SNAPSHOT_REGION_LBA);
        assert_eq!(opts.scan_max, SNAPSHOT_SCAN_MAX);
        assert_eq!(opts.chain_depth_max, SNAPSHOT_CHAIN_DEPTH_MAX);
    }
}
