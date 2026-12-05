//! recovery_audit.rs — Structured audit trail for ExoFS recovery operations.
//!
//! Records detailed audit events (phase start/end, repairs,
//! integrity violations) in a static ring buffer. Distinct from `recovery_log`
//! which is performance-oriented; `recovery_audit` is compliance- and trace-oriented.
//!
//! # Applied spec rules
//! - **OOM-02**: `try_reserve(1)` before every `Vec::push()`.
//! - **ARITH-02**: `checked_add` / `wrapping_add` for indices.
//! - **ONDISK-03**: no `AtomicU64` in `repr(C)` structs.

extern crate alloc;
use crate::fs::exofs::core::{EpochId, ExofsError, ExofsResult};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

// ── Constants ────────────────────────────────────────────────────────────────

/// Capacity of the audit ring buffer (power of 2).
pub const AUDIT_RING_CAPACITY: usize = 512;
const AUDIT_MASK: usize = AUDIT_RING_CAPACITY - 1;

const _: () = assert!(
    AUDIT_RING_CAPACITY.is_power_of_two(),
    "AUDIT_RING_CAPACITY doit être une puissance de 2"
);

// ── Global singleton ─────────────────────────────────────────────────────────

/// Global recovery audit trail.
pub static RECOVERY_AUDIT: RecoveryAudit = RecoveryAudit::new_const();

// ── Audit event kinds ────────────────────────────────────────────────────────

/// Kind of recovery audit event.
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AuditEventKind {
    /// Start of the recovery sequence.
    RecoveryStarted = 0x01,
    /// End of the recovery sequence (success).
    RecoveryCompleted = 0x02,
    /// End of the recovery sequence (failure).
    RecoveryFailed = 0x03,
    /// Start of an fsck phase.
    FsckPhaseStarted = 0x10,
    /// End of an fsck phase without errors.
    FsckPhaseClean = 0x11,
    /// End of an fsck phase with errors.
    FsckPhaseErrors = 0x12,
    /// Metadata repair applied.
    MetadataRepaired = 0x20,
    /// Orphan blob recovered to lost+found.
    OrphanRecovered = 0x21,
    /// Corrupt journal entry skipped.
    CorruptJournalSkipped = 0x22,
    /// Slot selected at boot.
    SlotSelected = 0x30,
    /// Epoch replayed at boot.
    EpochReplayed = 0x31,
    /// Checkpoint saved.
    CheckpointSaved = 0x40,
    /// Checkpoint restored.
    CheckpointRestored = 0x41,
    /// Invalid magic detected on header.
    InvalidMagicDetected = 0x50,
    /// Invalid checksum detected.
    ChecksumInvalid = 0x51,
    /// Structural integrity violation.
    StructureCorrupted = 0x52,
    /// Out-of-bounds access or invalid offset.
    OffsetOutOfBounds = 0x53,
    /// Repair skipped (dry-run mode).
    RepairSkippedDryRun = 0x60,
    /// Custom / extension event.
    Custom = 0xFF,
}

impl AuditEventKind {
    /// `true` if the event indicates an integrity anomaly.
    #[inline]
    pub fn is_integrity_violation(&self) -> bool {
        matches!(
            self,
            Self::InvalidMagicDetected
                | Self::ChecksumInvalid
                | Self::StructureCorrupted
                | Self::OffsetOutOfBounds
        )
    }

    /// `true` if the event indicates a performed repair.
    #[inline]
    pub fn is_repair(&self) -> bool {
        matches!(
            self,
            Self::MetadataRepaired | Self::OrphanRecovered | Self::CorruptJournalSkipped
        )
    }

    /// `true` if the event closes the recovery sequence.
    #[inline]
    pub fn is_terminal(&self) -> bool {
        matches!(self, Self::RecoveryCompleted | Self::RecoveryFailed)
    }

    /// Conversion from u8 (fallback = `Custom`).
    pub fn from_u8(v: u8) -> Self {
        match v {
            0x01 => Self::RecoveryStarted,
            0x02 => Self::RecoveryCompleted,
            0x03 => Self::RecoveryFailed,
            0x10 => Self::FsckPhaseStarted,
            0x11 => Self::FsckPhaseClean,
            0x12 => Self::FsckPhaseErrors,
            0x20 => Self::MetadataRepaired,
            0x21 => Self::OrphanRecovered,
            0x22 => Self::CorruptJournalSkipped,
            0x30 => Self::SlotSelected,
            0x31 => Self::EpochReplayed,
            0x40 => Self::CheckpointSaved,
            0x41 => Self::CheckpointRestored,
            0x50 => Self::InvalidMagicDetected,
            0x51 => Self::ChecksumInvalid,
            0x52 => Self::StructureCorrupted,
            0x53 => Self::OffsetOutOfBounds,
            0x60 => Self::RepairSkippedDryRun,
            _ => Self::Custom,
        }
    }
}

// ── Severity level ───────────────────────────────────────────────────────────

/// Severity level of an audit event.
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum AuditSeverity {
    /// Routine information.
    Info = 0,
    /// Warning: degraded state, but recoverable.
    Warning = 1,
    /// Error: anomaly corrected or ignored.
    Error = 2,
    /// Critical: potential data loss.
    Critical = 3,
}

impl AuditSeverity {
    /// Conversion from u8 (fallback = `Info`).
    pub fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Warning,
            2 => Self::Error,
            3 => Self::Critical,
            _ => Self::Info,
        }
    }
}

// ── Audit entry ──────────────────────────────────────────────────────────────

/// A recovery audit event.
///
/// Fixed size: 64 bytes.
#[derive(Clone, Copy, Debug)]
pub struct AuditEntry {
    /// TSC timestamp.
    pub tick: u64,
    /// Event kind.
    pub kind: AuditEventKind,
    /// Severity level.
    pub severity: AuditSeverity,
    /// Padding.
    pub _pad: [u8; 6],
    /// Associated EpochId (0 if N/A).
    pub epoch_id: u64,
    /// Secondary identifier (slot_id, phase, checkpoint_id, etc.).
    pub target: u64,
    /// Number of occurrences or attached errors.
    pub count: u32,
    /// ExofsError code (0 = none).
    pub err_code: u32,
    /// Additional 16-byte details.
    pub detail: [u8; 16],
}

impl AuditEntry {
    /// Zeroed entry (initialization value).
    pub const fn zeroed() -> Self {
        Self {
            tick: 0,
            kind: AuditEventKind::Custom,
            severity: AuditSeverity::Info,
            _pad: [0; 6],
            epoch_id: 0,
            target: 0,
            count: 0,
            err_code: 0,
            detail: [0; 16],
        }
    }

    /// Builds a simple informational entry.
    pub fn info(kind: AuditEventKind, epoch_id: u64, target: u64) -> Self {
        Self {
            tick: crate::arch::time::read_ticks(),
            kind,
            severity: AuditSeverity::Info,
            _pad: [0; 6],
            epoch_id,
            target,
            count: 0,
            err_code: 0,
            detail: [0; 16],
        }
    }

    /// Builds an error entry with code and counter.
    pub fn error(
        kind: AuditEventKind,
        severity: AuditSeverity,
        epoch_id: u64,
        target: u64,
        count: u32,
        err_code: u32,
    ) -> Self {
        Self {
            tick: crate::arch::time::read_ticks(),
            kind,
            severity,
            _pad: [0; 6],
            epoch_id,
            target,
            count,
            err_code,
            detail: [0; 16],
        }
    }

    /// Builds an entry with 16 bytes of detail.
    pub fn with_detail(
        kind: AuditEventKind,
        severity: AuditSeverity,
        epoch_id: u64,
        target: u64,
        detail: [u8; 16],
    ) -> Self {
        Self {
            tick: crate::arch::time::read_ticks(),
            kind,
            severity,
            _pad: [0; 6],
            epoch_id,
            target,
            count: 0,
            err_code: 0,
            detail,
        }
    }
}

// ── Ring buffer slot ─────────────────────────────────────────────────────────

struct AuditSlot(core::cell::UnsafeCell<AuditEntry>);

impl AuditSlot {
    const fn new() -> Self {
        Self(core::cell::UnsafeCell::new(AuditEntry::zeroed()))
    }

    /// # Safety: index reserved via `head.fetch_add`.
    unsafe fn write(&self, entry: AuditEntry) {
        self.0.get().write(entry);
    }

    /// # Safety: diagnostic read without additional synchronization.
    unsafe fn read(&self) -> AuditEntry {
        self.0.get().read()
    }
}

unsafe impl Sync for AuditSlot {}

// ── Main structure ───────────────────────────────────────────────────────────

/// Lock-free circular audit trail for ExoFS recovery.
pub struct RecoveryAudit {
    ring: [AuditSlot; AUDIT_RING_CAPACITY],
    head: AtomicU64,
    total: AtomicU64,
    violation_count: AtomicUsize,
    repair_count: AtomicUsize,
    critical_count: AtomicUsize,
}

impl RecoveryAudit {
    /// Builds an empty trail (usable in a `static`).
    pub const fn new_const() -> Self {
        const SLOT: AuditSlot = AuditSlot::new();
        Self {
            ring: [SLOT; AUDIT_RING_CAPACITY],
            head: AtomicU64::new(0),
            total: AtomicU64::new(0),
            violation_count: AtomicUsize::new(0),
            repair_count: AtomicUsize::new(0),
            critical_count: AtomicUsize::new(0),
        }
    }

    // ── Recording ────────────────────────────────────────────────────────────

    /// Records an audit event in the ring buffer.
    pub fn record(&self, entry: AuditEntry) {
        let idx = self.head.fetch_add(1, Ordering::Relaxed) as usize & AUDIT_MASK;
        // SAFETY: idx is in [0, AUDIT_MASK].
        unsafe {
            self.ring[idx].write(entry);
        }
        self.total.fetch_add(1, Ordering::Relaxed);

        if entry.kind.is_integrity_violation() {
            self.violation_count.fetch_add(1, Ordering::Relaxed);
        }
        if entry.kind.is_repair() {
            self.repair_count.fetch_add(1, Ordering::Relaxed);
        }
        if entry.severity == AuditSeverity::Critical {
            self.critical_count.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Records the start of a recovery sequence.
    /// Records initialization of the recovery module.
    pub fn record_init(&self) {
        use crate::fs::exofs::core::types::EpochId;
        self.record_recovery_started(EpochId(0));
    }

    pub fn record_recovery_started(&self, epoch_id: EpochId) {
        self.record(AuditEntry::info(
            AuditEventKind::RecoveryStarted,
            epoch_id.0,
            0,
        ));
    }

    /// Records the successful end of a recovery sequence.
    pub fn record_recovery_completed(&self, epoch_id: EpochId, repairs: u32) {
        self.record(AuditEntry::error(
            AuditEventKind::RecoveryCompleted,
            AuditSeverity::Info,
            epoch_id.0,
            0,
            repairs,
            0,
        ));
    }

    /// Records a recovery failure.
    pub fn record_recovery_failed(&self, epoch_id: EpochId, err_code: u32) {
        self.record(AuditEntry::error(
            AuditEventKind::RecoveryFailed,
            AuditSeverity::Critical,
            epoch_id.0,
            0,
            0,
            err_code,
        ));
    }

    /// Records the start of an fsck phase.
    pub fn record_phase_started(&self, phase: u8) {
        self.record(AuditEntry::info(
            AuditEventKind::FsckPhaseStarted,
            0,
            phase as u64,
        ));
    }

    /// Records the end of an fsck phase.
    pub fn record_phase_done(&self, phase: u8, errors: u32) {
        let kind = if errors == 0 {
            AuditEventKind::FsckPhaseClean
        } else {
            AuditEventKind::FsckPhaseErrors
        };
        let sev = if errors == 0 {
            AuditSeverity::Info
        } else {
            AuditSeverity::Warning
        };
        self.record(AuditEntry::error(kind, sev, 0, phase as u64, errors, 0));
    }

    /// Records a metadata repair.
    pub fn record_metadata_repaired(&self, target_offset: u64, detail: [u8; 16]) {
        self.record(AuditEntry::with_detail(
            AuditEventKind::MetadataRepaired,
            AuditSeverity::Warning,
            0,
            target_offset,
            detail,
        ));
    }

    /// Records the recovery of an orphan blob.
    pub fn record_orphan_recovered(&self, blob_id_prefix: [u8; 16]) {
        self.record(AuditEntry::with_detail(
            AuditEventKind::OrphanRecovered,
            AuditSeverity::Warning,
            0,
            0,
            blob_id_prefix,
        ));
    }

    /// Records an invalid magic.
    pub fn record_invalid_magic(&self, offset: u64, got: u64) {
        let mut detail = [0u8; 16];
        detail[0..8].copy_from_slice(&got.to_le_bytes());
        self.record(AuditEntry::with_detail(
            AuditEventKind::InvalidMagicDetected,
            AuditSeverity::Error,
            0,
            offset,
            detail,
        ));
    }

    /// Records an invalid checksum.
    pub fn record_checksum_invalid(&self, offset: u64, expected: u32, got: u32) {
        let mut detail = [0u8; 16];
        detail[0..4].copy_from_slice(&expected.to_le_bytes());
        detail[4..8].copy_from_slice(&got.to_le_bytes());
        self.record(AuditEntry::error(
            AuditEventKind::ChecksumInvalid,
            AuditSeverity::Error,
            0,
            offset,
            0,
            got,
        ));
    }

    /// Records slot selection.
    pub fn record_slot_selected(&self, slot_id: u8, epoch_id: u64) {
        self.record(AuditEntry::info(
            AuditEventKind::SlotSelected,
            epoch_id,
            slot_id as u64,
        ));
    }

    /// Records an epoch replay.
    pub fn record_epoch_replayed(&self, epoch_id: EpochId, n_replayed: u32) {
        self.record(AuditEntry::error(
            AuditEventKind::EpochReplayed,
            AuditSeverity::Info,
            epoch_id.0,
            0,
            n_replayed,
            0,
        ));
    }

    /// Records saving a checkpoint.
    pub fn record_checkpoint_saved(&self, checkpoint_id: u64, phase: u8) {
        let mut e = AuditEntry::info(AuditEventKind::CheckpointSaved, 0, checkpoint_id);
        e.err_code = phase as u32;
        self.record(e);
    }

    /// Records a corrupted structure.
    pub fn record_structure_corrupted(&self, offset: u64, err_code: u32) {
        self.record(AuditEntry::error(
            AuditEventKind::StructureCorrupted,
            AuditSeverity::Error,
            0,
            offset,
            0,
            err_code,
        ));
    }

    // ── Read ─────────────────────────────────────────────────────────────────

    /// Total number of recorded events.
    #[inline]
    pub fn total(&self) -> u64 {
        self.total.load(Ordering::Relaxed)
    }

    /// Number of entries currently in the ring.
    #[inline]
    pub fn len(&self) -> usize {
        (self.total.load(Ordering::Relaxed) as usize).min(AUDIT_RING_CAPACITY)
    }

    /// `true` if no events have been recorded.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.total.load(Ordering::Relaxed) == 0
    }

    /// Number of recorded integrity violations.
    #[inline]
    pub fn violation_count(&self) -> usize {
        self.violation_count.load(Ordering::Relaxed)
    }

    /// Number of recorded repairs.
    #[inline]
    pub fn repair_count(&self) -> usize {
        self.repair_count.load(Ordering::Relaxed)
    }

    /// Number of recorded critical events.
    #[inline]
    pub fn critical_count(&self) -> usize {
        self.critical_count.load(Ordering::Relaxed)
    }

    /// Reads the `n` most recent events.
    ///
    /// # Rule OOM-02
    /// `try_reserve` before every `push`.
    pub fn read_recent(&self, n: usize) -> ExofsResult<Vec<AuditEntry>> {
        let n = n.min(AUDIT_RING_CAPACITY);
        let total = self.total.load(Ordering::Relaxed) as usize;
        let n = n.min(total);

        let mut out = Vec::new();
        out.try_reserve(n).map_err(|_| ExofsError::NoMemory)?;

        let head = self.head.load(Ordering::Relaxed) as usize;
        for i in 0..n {
            let slot_idx = head.wrapping_sub(n).wrapping_add(i) & AUDIT_MASK;
            // SAFETY: slot_idx in [0, AUDIT_MASK].
            let entry = unsafe { self.ring[slot_idx].read() };
            out.push(entry);
        }

        Ok(out)
    }

    /// Reads all events in the ring.
    pub fn read_all(&self) -> ExofsResult<Vec<AuditEntry>> {
        self.read_recent(AUDIT_RING_CAPACITY)
    }

    /// Reads events of a given kind among the last `n`.
    ///
    /// # Rule OOM-02
    /// `try_reserve(1)` before every `push`.
    pub fn read_by_kind(&self, kind: AuditEventKind, n: usize) -> ExofsResult<Vec<AuditEntry>> {
        let all = self.read_recent(n)?;
        let mut out = Vec::new();
        for entry in &all {
            if entry.kind as u8 == kind as u8 {
                out.try_reserve(1).map_err(|_| ExofsError::NoMemory)?;
                out.push(*entry);
            }
        }
        Ok(out)
    }

    /// Reads all events of severity ≥ `min_sev` among the last `n`.
    ///
    /// # Rule OOM-02
    /// `try_reserve(1)` before every `push`.
    pub fn read_by_severity(
        &self,
        min_sev: AuditSeverity,
        n: usize,
    ) -> ExofsResult<Vec<AuditEntry>> {
        let all = self.read_recent(n)?;
        let mut out = Vec::new();
        for entry in &all {
            if entry.severity >= min_sev {
                out.try_reserve(1).map_err(|_| ExofsError::NoMemory)?;
                out.push(*entry);
            }
        }
        Ok(out)
    }

    /// Reads all integrity violation events among the last `n`.
    pub fn read_violations(&self, n: usize) -> ExofsResult<Vec<AuditEntry>> {
        let all = self.read_recent(n)?;
        let mut out = Vec::new();
        for entry in &all {
            if entry.kind.is_integrity_violation() {
                out.try_reserve(1).map_err(|_| ExofsError::NoMemory)?;
                out.push(*entry);
            }
        }
        Ok(out)
    }

    // ── Reset ────────────────────────────────────────────────────────────────

    /// Resets the trail to zero.
    ///
    /// # Safety
    /// Callable only during an exclusive init phase.
    pub fn clear(&self) {
        self.head.store(0, Ordering::SeqCst);
        self.total.store(0, Ordering::SeqCst);
        self.violation_count.store(0, Ordering::SeqCst);
        self.repair_count.store(0, Ordering::SeqCst);
        self.critical_count.store(0, Ordering::SeqCst);
    }

    // ── Health check ─────────────────────────────────────────────────────────

    /// `true` if no integrity violations and no critical events.
    #[inline]
    pub fn is_clean(&self) -> bool {
        self.violation_count() == 0 && self.critical_count() == 0
    }

    /// Returns a diagnostic snapshot.
    pub fn diagnostic(&self) -> AuditDiagnostic {
        AuditDiagnostic {
            capacity: AUDIT_RING_CAPACITY,
            total_events: self.total(),
            current_len: self.len(),
            violations: self.violation_count(),
            repairs: self.repair_count(),
            critical: self.critical_count(),
            is_clean: self.is_clean(),
        }
    }
}

// ── Diagnostic snapshot ──────────────────────────────────────────────────────

/// Diagnostic view of the audit trail.
#[derive(Clone, Copy, Debug)]
pub struct AuditDiagnostic {
    /// Maximum ring capacity.
    pub capacity: usize,
    /// Total recorded events.
    pub total_events: u64,
    /// Current count in the ring.
    pub current_len: usize,
    /// Integrity violations.
    pub violations: usize,
    /// Repairs performed.
    pub repairs: usize,
    /// Critical events.
    pub critical: usize,
    /// `true` if no violations or critical events.
    pub is_clean: bool,
}

// ── Unit tests ───────────────────────────────────────────────────────────────

#[cfg(test)]
use crate::fs::exofs::test_support::TestUnwrapExt;
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_record_and_read() {
        let audit = RecoveryAudit::new_const();
        assert!(audit.is_empty());
        audit.record_recovery_started(EpochId(1));
        assert_eq!(audit.total(), 1);
        let entries = audit.read_recent(10).test_unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].kind as u8, AuditEventKind::RecoveryStarted as u8);
    }

    #[test]
    fn test_violation_counting() {
        let audit = RecoveryAudit::new_const();
        audit.record_invalid_magic(0x1000, 0xDEAD);
        audit.record_checksum_invalid(0x2000, 0xAA, 0xBB);
        assert_eq!(audit.violation_count(), 2);
    }

    #[test]
    fn test_ring_wrap() {
        let audit = RecoveryAudit::new_const();
        for i in 0..(AUDIT_RING_CAPACITY + 5) {
            audit.record(AuditEntry::info(AuditEventKind::Custom, 0, i as u64));
        }
        assert_eq!(audit.len(), AUDIT_RING_CAPACITY);
    }

    #[test]
    fn test_is_clean() {
        let audit = RecoveryAudit::new_const();
        audit.record_recovery_started(EpochId(1));
        assert!(audit.is_clean());
        audit.record_invalid_magic(0, 0);
        assert!(!audit.is_clean());
    }

    #[test]
    fn test_clear() {
        let audit = RecoveryAudit::new_const();
        audit.record_recovery_started(EpochId(42));
        audit.clear();
        assert!(audit.is_empty());
        assert_eq!(audit.violation_count(), 0);
    }
}
