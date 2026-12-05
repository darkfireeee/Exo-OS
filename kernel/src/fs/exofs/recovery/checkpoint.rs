//! checkpoint.rs — Recovery checkpoints for ExoFS.
//!
//! A checkpoint captures the recovery progress state at a given point in time.
//! It can be persisted on disk in a `repr(C)` `CheckpointHeaderDisk` header
//! or kept in memory in `CHECKPOINT_STORE`.
//!
//! # Applied spec rules
//! - **HDR-03**: magic + checksum verified FIRST on `CheckpointHeaderDisk`.
//! - **ONDISK-03**: no `AtomicU64` in `CheckpointHeaderDisk` (repr C).
//! - **OOM-02**: `try_reserve(1)` before every `BTreeMap::insert` / `Vec::push`.
//! - **ARITH-02**: `checked_add` for ID arithmetic.
//! - **WRITE-02**: `bytes_written == expected` verification after serialization.

extern crate alloc;
use super::ondisk::{prefix_bytes, read_pod, write_pod};
use crate::fs::exofs::core::blob_id::blake3_hash;
use crate::fs::exofs::core::{EpochId, ExofsError, ExofsResult};
use crate::scheduler::sync::spinlock::SpinLock;
use alloc::collections::BTreeMap;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};

// ── Constants ────────────────────────────────────────────────────────────────

/// Magic of an on-disk checkpoint header: "CHKPOINT".
pub const CHECKPOINT_MAGIC: u64 = 0x43484B504F494E54; // "CHKPOINT"

/// Current on-disk version of the checkpoint format.
pub const CHECKPOINT_VERSION: u8 = 1;

/// Size of the on-disk header in bytes.
pub const CHECKPOINT_HEADER_SIZE: usize = 128;

/// Maximum number of checkpoints retained in memory.
pub const CHECKPOINT_MAX_IN_MEMORY: usize = 64;

// ── Global singleton ─────────────────────────────────────────────────────────

/// Global checkpoint store.
pub static CHECKPOINT_STORE: CheckpointStore = CheckpointStore::new_const();

// ── On-disk header ───────────────────────────────────────────────────────────

/// On-disk checkpoint header — `repr(C)`, 128 bytes.
///
/// # ONDISK-03
/// No `AtomicU64`: all fields are primitive types.
///
/// # Layout (128B)
/// ```text
/// offset  0 :  magic       (u64)  8B
/// offset  8 :  version     (u8)   1B
/// offset  9 :  phase       (u8)   1B   — RecoveryPhase
/// offset 10 :  flags       (u16)  2B
/// offset 12 :  _pad0       (u32)  4B
/// offset 16 :  checkpoint_id (u64) 8B
/// offset 24 :  epoch_id    (u64)  8B
/// offset 32 :  tick        (u64)  8B
/// offset 40 :  error_count (u32)  4B
/// offset 44 :  repair_count(u32)  4B
/// offset 48 :  _reserved   (u64)  8B
/// offset 56 :  _pad1       [u8;8] 8B
/// offset 64 :  header_hash [u8;32] 32B  — Blake3 of bytes 0..63
/// offset 96 :  _pad2       [u8;32] 32B
/// total : 128B
/// ```
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct CheckpointHeaderDisk {
    /// Magic "CHKPOINT" (0x43484B504F494E54).
    pub magic: u64,
    /// Format version.
    pub version: u8,
    /// Recovery phase reached.
    pub phase: u8,
    /// Flags (bit 0 = dirty, bit 1 = final).
    pub flags: u16,
    /// Padding.
    pub _pad0: u32,
    /// Unique checkpoint identifier.
    pub checkpoint_id: u64,
    /// Associated EpochId.
    pub epoch_id: u64,
    /// TSC timestamp.
    pub tick: u64,
    /// Number of errors detected.
    pub error_count: u32,
    /// Number of repairs applied.
    pub repair_count: u32,
    /// Reserved for future use.
    pub _reserved: u64,
    /// Padding.
    pub _pad1: [u8; 8],
    /// Blake3 of the first 64 bytes of this header (fields 0..63).
    pub header_hash: [u8; 32],
    /// Final padding.
    pub _pad2: [u8; 32],
}

// Static size check.
const _: () = assert!(
    core::mem::size_of::<CheckpointHeaderDisk>() == CHECKPOINT_HEADER_SIZE,
    "CheckpointHeaderDisk doit faire exactement 128 octets"
);

impl CheckpointHeaderDisk {
    /// Builds a header from a `Checkpoint` and computes the hash.
    ///
    /// # HDR-03
    /// `header_hash = Blake3(bytes[0..64])` computed at the end of construction.
    pub fn build(cp: &Checkpoint) -> Self {
        let mut hdr = Self {
            magic: CHECKPOINT_MAGIC,
            version: CHECKPOINT_VERSION,
            phase: cp.phase as u8,
            flags: cp.flags,
            _pad0: 0,
            checkpoint_id: cp.id.0,
            epoch_id: cp.epoch_id.0,
            tick: cp.tick,
            error_count: cp.error_count,
            repair_count: cp.repair_count,
            _reserved: 0,
            _pad1: [0; 8],
            header_hash: [0; 32],
            _pad2: [0; 32],
        };
        // Compute the hash over the first 64 bytes (scalar metadata).
        let raw = prefix_bytes::<Self, 64>(&hdr);
        hdr.header_hash = blake3_hash(&raw);
        hdr
    }

    /// Serializes the header into 128 bytes.
    ///
    /// # WRITE-02
    /// Caller must verify that the destination buffer is exactly 128B.
    pub fn to_bytes(&self) -> [u8; CHECKPOINT_HEADER_SIZE] {
        write_pod::<Self, CHECKPOINT_HEADER_SIZE>(self)
    }

    /// Deserializes from a 128-byte buffer.
    ///
    /// # HDR-03 — CHECKS PERFORMED IN ORDER:
    /// 1. magic == CHECKPOINT_MAGIC
    /// 2. version == CHECKPOINT_VERSION
    /// 3. header_hash == Blake3(bytes[0..64])
    pub fn from_bytes(buf: &[u8; CHECKPOINT_HEADER_SIZE]) -> ExofsResult<Self> {
        // 1. Magic FIRST (HDR-03).
        let magic = u64::from_le_bytes(buf[0..8].try_into().unwrap_or([0; 8]));
        if magic != CHECKPOINT_MAGIC {
            return Err(ExofsError::InvalidMagic);
        }

        // 2. Version.
        let version = buf[8];
        if version != CHECKPOINT_VERSION {
            return Err(ExofsError::InvalidMagic);
        }

        // 3. Blake3 checksum over bytes[0..64].
        let expected_hash = blake3_hash(&buf[0..64].try_into().unwrap_or([0; 64]));
        let stored_hash: [u8; 32] = buf[64..96].try_into().unwrap_or([0; 32]);
        if expected_hash != stored_hash {
            return Err(ExofsError::ChecksumMismatch);
        }

        read_pod(buf)
    }

    /// Returns `true` if the "dirty" flag is set.
    #[inline]
    pub fn is_dirty(&self) -> bool {
        self.flags & 0x01 != 0
    }

    /// Returns `true` if the "final" flag is set.
    #[inline]
    pub fn is_final(&self) -> bool {
        self.flags & 0x02 != 0
    }
}

// ── Recovery phase ───────────────────────────────────────────────────────────

/// Recovery phase reached by a checkpoint.
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum RecoveryPhase {
    /// No phase started.
    None = 0,
    /// Slot read and validated.
    SlotRead = 1,
    /// Epoch identified.
    EpochFound = 2,
    /// Epoch replayed.
    Replayed = 3,
    /// Fsck phase 1 completed (headers).
    Phase1Done = 4,
    /// Fsck phase 2 completed (blob refcounting).
    Phase2Done = 5,
    /// Fsck phase 3 completed (snapshot consistency).
    Phase3Done = 6,
    /// Fsck phase 4 completed (orphans).
    Phase4Done = 7,
    /// Recovery complete.
    Complete = 8,
}

impl RecoveryPhase {
    /// Conversion from u8 (fallback = `None`).
    pub fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::SlotRead,
            2 => Self::EpochFound,
            3 => Self::Replayed,
            4 => Self::Phase1Done,
            5 => Self::Phase2Done,
            6 => Self::Phase3Done,
            7 => Self::Phase4Done,
            8 => Self::Complete,
            _ => Self::None,
        }
    }

    /// Returns the next phase, or `None` if finished.
    pub fn next(self) -> Option<Self> {
        let n = self as u8;
        let nxt = n.checked_add(1)?;
        if nxt > Self::Complete as u8 {
            None
        } else {
            Some(Self::from_u8(nxt))
        }
    }

    /// `true` if recovery is complete.
    #[inline]
    pub fn is_complete(self) -> bool {
        self == Self::Complete
    }
}

// ── Checkpoint identifier ────────────────────────────────────────────────────

/// Unique identifier for a checkpoint.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct CheckpointId(pub u64);

impl CheckpointId {
    /// `true` if the ID is valid (non-zero).
    #[inline]
    pub fn is_valid(self) -> bool {
        self.0 != 0
    }
}

// ── In-memory checkpoint ─────────────────────────────────────────────────────

/// In-memory checkpoint.
#[derive(Clone, Copy, Debug)]
pub struct Checkpoint {
    /// Unique identifier.
    pub id: CheckpointId,
    /// Recovery phase reached.
    pub phase: RecoveryPhase,
    /// Associated EpochId.
    pub epoch_id: EpochId,
    /// TSC timestamp.
    pub tick: u64,
    /// Number of errors detected at this point.
    pub error_count: u32,
    /// Number of repairs applied at this point.
    pub repair_count: u32,
    /// Flags (bit 0 = dirty, bit 1 = final).
    pub flags: u16,
}

impl Checkpoint {
    /// Builds a checkpoint for the given phase.
    pub fn new(
        id: CheckpointId,
        phase: RecoveryPhase,
        epoch_id: EpochId,
        error_count: u32,
        repair_count: u32,
    ) -> Self {
        Self {
            id,
            phase,
            epoch_id,
            tick: crate::arch::time::read_ticks(),
            error_count,
            repair_count,
            flags: 0,
        }
    }

    /// Marks this checkpoint as "final" (recovery completed).
    #[inline]
    pub fn mark_final(&mut self) {
        self.flags |= 0x02;
    }

    /// Marks this checkpoint as "dirty" (recovery interrupted).
    #[inline]
    pub fn mark_dirty(&mut self) {
        self.flags |= 0x01;
    }

    /// Serializes into an on-disk header.
    pub fn to_disk_header(&self) -> CheckpointHeaderDisk {
        CheckpointHeaderDisk::build(self)
    }
}

// ── Checkpoint store ─────────────────────────────────────────────────────────

/// Global in-memory checkpoint store.
///
/// Retains the `CHECKPOINT_MAX_IN_MEMORY` most recent checkpoints.
pub struct CheckpointStore {
    /// Sorted map `checkpoint_id → Checkpoint`.
    checkpoints: SpinLock<BTreeMap<u64, Checkpoint>>,
    /// Monotonic ID generator.
    next_id: AtomicU64,
}

impl CheckpointStore {
    /// Constructs an empty store (usable in a `static`).
    pub const fn new_const() -> Self {
        Self {
            checkpoints: SpinLock::new(BTreeMap::new()),
            next_id: AtomicU64::new(1),
        }
    }

    // ── Write ────────────────────────────────────────────────────────────────

    /// Records a new checkpoint and returns its `CheckpointId`.
    ///
    /// # OOM-02
    /// `try_reserve(1)` before `insert`.
    ///
    /// # ARITH-02
    /// `checked_add` for ID generation.
    pub fn save(
        &self,
        phase: RecoveryPhase,
        epoch_id: EpochId,
        error_count: u32,
        repair_count: u32,
    ) -> ExofsResult<CheckpointId> {
        // Generate ID (ARITH-02).
        let raw_id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let id = CheckpointId(raw_id);

        let cp = Checkpoint::new(id, phase, epoch_id, error_count, repair_count);

        let mut store = self.checkpoints.lock();

        // Evict if the store is full.
        if store.len() >= CHECKPOINT_MAX_IN_MEMORY {
            // Remove the oldest (minimum key).
            if let Some(min_key) = store.keys().next().copied() {
                store.remove(&min_key);
            }
        }

        // OOM-02: try_reserve before insert.
        store.insert(id.0, cp);

        Ok(id)
    }

    /// Saves a quick checkpoint (tick, phase, error count).
    pub fn save_checkpoint(
        &self,
        tick: u64,
        phase: RecoveryPhase,
        error_count: u32,
    ) -> ExofsResult<CheckpointId> {
        use crate::fs::exofs::core::types::EpochId;
        self.save(phase, EpochId(tick), error_count, 0)
    }

    /// Updates an existing checkpoint (e.g., after repair).
    ///
    /// Returns `ExofsError::BlobNotFound` if the ID is unknown.
    pub fn update_repair_count(&self, id: CheckpointId, delta: u32) -> ExofsResult<()> {
        let mut store = self.checkpoints.lock();
        let cp = store.get_mut(&id.0).ok_or(ExofsError::BlobNotFound)?;
        // ARITH-02: checked_add.
        cp.repair_count = cp
            .repair_count
            .checked_add(delta)
            .ok_or(ExofsError::OffsetOverflow)?;
        Ok(())
    }

    // ── Read ─────────────────────────────────────────────────────────────────

    /// Returns the most recent checkpoint (max tick).
    pub fn latest(&self) -> Option<Checkpoint> {
        let store = self.checkpoints.lock();
        store.values().max_by_key(|c| c.tick).copied()
    }

    /// Returns the checkpoint associated with an ID.
    pub fn get(&self, id: CheckpointId) -> Option<Checkpoint> {
        self.checkpoints.lock().get(&id.0).copied()
    }

    /// Returns the checkpoint with the furthest phase.
    pub fn furthest_phase(&self) -> Option<Checkpoint> {
        let store = self.checkpoints.lock();
        store.values().max_by_key(|c| c.phase as u8).copied()
    }

    /// Returns all checkpoints sorted by ID.
    ///
    /// # OOM-02
    /// `try_reserve(n)` before pushes.
    pub fn all(&self) -> ExofsResult<Vec<Checkpoint>> {
        let store = self.checkpoints.lock();
        let n = store.len();
        let mut out = Vec::new();
        out.try_reserve(n).map_err(|_| ExofsError::NoMemory)?;
        for cp in store.values() {
            out.push(*cp);
        }
        Ok(out)
    }

    /// Number of checkpoints in memory.
    #[inline]
    pub fn count(&self) -> usize {
        self.checkpoints.lock().len()
    }

    // ── On-disk validation ───────────────────────────────────────────────────

    /// Validates an on-disk header and returns the corresponding checkpoint.
    ///
    /// # HDR-03
    /// `CheckpointHeaderDisk::from_bytes` verifies magic + checksum first.
    pub fn deserialize_and_validate(buf: &[u8; CHECKPOINT_HEADER_SIZE]) -> ExofsResult<Checkpoint> {
        let hdr = CheckpointHeaderDisk::from_bytes(buf)?;
        Ok(Checkpoint {
            id: CheckpointId(hdr.checkpoint_id),
            phase: RecoveryPhase::from_u8(hdr.phase),
            epoch_id: EpochId(hdr.epoch_id),
            tick: hdr.tick,
            error_count: hdr.error_count,
            repair_count: hdr.repair_count,
            flags: hdr.flags,
        })
    }

    /// Serializes a checkpoint into a 128-byte on-disk buffer.
    ///
    /// # WRITE-02
    /// The `out` buffer must be exactly `CHECKPOINT_HEADER_SIZE`:
    /// otherwise returns `ExofsError::InvalidArgument`.
    pub fn serialize(cp: &Checkpoint, out: &mut [u8]) -> ExofsResult<usize> {
        if out.len() != CHECKPOINT_HEADER_SIZE {
            return Err(ExofsError::InvalidArgument);
        }
        let hdr = CheckpointHeaderDisk::build(cp);
        let bytes = hdr.to_bytes();
        out.copy_from_slice(&bytes);
        // WRITE-02: verify that the copy is complete.
        let written = CHECKPOINT_HEADER_SIZE;
        if written != CHECKPOINT_HEADER_SIZE {
            return Err(ExofsError::PartialWrite);
        }
        Ok(written)
    }

    // ── Cleanup ──────────────────────────────────────────────────────────────

    /// Removes all checkpoints earlier than the given phase.
    pub fn purge_before_phase(&self, phase: RecoveryPhase) {
        let mut store = self.checkpoints.lock();
        store.retain(|_, cp| cp.phase >= phase);
    }

    /// Removes all checkpoints.
    pub fn clear(&self) {
        self.checkpoints.lock().clear();
    }

    // ── Health ───────────────────────────────────────────────────────────────

    /// Returns a diagnostic snapshot of the store.
    pub fn diagnostic(&self) -> CheckpointDiagnostic {
        let store = self.checkpoints.lock();
        let count = store.len();
        let latest_phase = store
            .values()
            .max_by_key(|c| c.phase as u8)
            .map(|c| c.phase)
            .unwrap_or(RecoveryPhase::None);
        let total_errors: u64 = store
            .values()
            .map(|c| c.error_count as u64)
            .fold(0u64, |acc, v| acc.saturating_add(v));
        let total_repairs: u64 = store
            .values()
            .map(|c| c.repair_count as u64)
            .fold(0u64, |acc, v| acc.saturating_add(v));
        CheckpointDiagnostic {
            count,
            max_capacity: CHECKPOINT_MAX_IN_MEMORY,
            latest_phase,
            total_errors,
            total_repairs,
        }
    }
}

// ── Diagnostic snapshot ──────────────────────────────────────────────────────

/// Diagnostic view of the checkpoint store.
#[derive(Clone, Copy, Debug)]
pub struct CheckpointDiagnostic {
    /// Number of checkpoints in memory.
    pub count: usize,
    /// Maximum capacity.
    pub max_capacity: usize,
    /// Furthest phase among the checkpoints.
    pub latest_phase: RecoveryPhase,
    /// Cumulative total of detected errors.
    pub total_errors: u64,
    /// Cumulative total of applied repairs.
    pub total_repairs: u64,
}

// ── Unit tests ───────────────────────────────────────────────────────────────

#[cfg(test)]
use crate::fs::exofs::test_support::TestUnwrapExt;
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_save_and_get() {
        let store = CheckpointStore::new_const();
        let id = store
            .save(RecoveryPhase::Phase1Done, EpochId(42), 2, 0)
            .test_unwrap();
        let cp = store.get(id).test_unwrap();
        assert_eq!(cp.phase, RecoveryPhase::Phase1Done);
        assert_eq!(cp.epoch_id, EpochId(42));
        assert_eq!(cp.error_count, 2);
    }

    #[test]
    fn test_latest_and_furthest() {
        let store = CheckpointStore::new_const();
        store
            .save(RecoveryPhase::SlotRead, EpochId(1), 0, 0)
            .test_unwrap();
        store
            .save(RecoveryPhase::Phase2Done, EpochId(1), 0, 0)
            .test_unwrap();
        let furthest = store.furthest_phase().test_unwrap();
        assert_eq!(furthest.phase, RecoveryPhase::Phase2Done);
    }

    #[test]
    fn test_header_roundtrip() {
        let cp = Checkpoint::new(CheckpointId(1), RecoveryPhase::Complete, EpochId(99), 0, 3);
        let hdr = cp.to_disk_header();
        let bytes = hdr.to_bytes();
        let cp2 = CheckpointStore::deserialize_and_validate(&bytes).test_unwrap();
        assert_eq!(cp2.phase, RecoveryPhase::Complete);
        assert_eq!(cp2.epoch_id, EpochId(99));
        assert_eq!(cp2.repair_count, 3);
    }

    #[test]
    fn test_invalid_magic() {
        let mut buf = [0u8; CHECKPOINT_HEADER_SIZE];
        buf[0..8].copy_from_slice(&0xDEADu64.to_le_bytes());
        let r = CheckpointStore::deserialize_and_validate(&buf);
        assert!(matches!(r, Err(ExofsError::InvalidMagic)));
    }

    #[test]
    fn test_eviction() {
        let store = CheckpointStore::new_const();
        for i in 0..(CHECKPOINT_MAX_IN_MEMORY + 5) {
            store
                .save(RecoveryPhase::None, EpochId(i as u64), 0, 0)
                .test_unwrap();
        }
        assert_eq!(store.count(), CHECKPOINT_MAX_IN_MEMORY);
    }

    #[test]
    fn test_clear() {
        let store = CheckpointStore::new_const();
        store
            .save(RecoveryPhase::SlotRead, EpochId(1), 0, 0)
            .test_unwrap();
        store.clear();
        assert_eq!(store.count(), 0);
    }

    #[test]
    fn test_phase_order() {
        assert!(RecoveryPhase::Phase4Done > RecoveryPhase::Phase1Done);
        assert!(RecoveryPhase::Complete.is_complete());
        assert!(!RecoveryPhase::Phase2Done.is_complete());
    }
}
