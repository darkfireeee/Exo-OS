//! recovery_log.rs — Circular event log for ExoFS recovery (no_std).
//!
//! Implements a lock-free ring buffer of `RECOVERY_LOG_CAPACITY` entries with
//! atomic access. No dynamic allocation: all entries are stored in a
//! fixed-size static array.
//!
//! # Applied spec rules
//! - **OOM-02**: no heap allocation; static ring buffer.
//! - **ARITH-02**: `checked_add` / `wrapping_add` for indices.
//! - **ONDISK-03**: no `AtomicU64` in `repr(C)` structs.

extern crate alloc;
use crate::fs::exofs::core::{ExofsError, ExofsResult};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

// ── Constants ────────────────────────────────────────────────────────────────

/// Capacity of the circular buffer (power of 2 for fast masking).
pub const RECOVERY_LOG_CAPACITY: usize = 2048;
const CAPACITY_MASK: usize = RECOVERY_LOG_CAPACITY - 1;

// Static check that capacity is a power of 2.
const _: () = assert!(
    RECOVERY_LOG_CAPACITY.is_power_of_two(),
    "RECOVERY_LOG_CAPACITY doit être une puissance de 2"
);

// ── Global singleton ─────────────────────────────────────────────────────────

/// Global recovery log, statically initialized.
pub static RECOVERY_LOG: RecoveryLog = RecoveryLog::new_const();

// ── Event categories ─────────────────────────────────────────────────────────

/// Primary category of a recovery event.
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecoveryLogCategory {
    /// Start of the boot recovery sequence.
    BootStart = 0x01,
    /// Selection of the best A/B/C slot.
    SlotSelected = 0x02,
    /// Start of epoch replay.
    ReplayStart = 0x03,
    /// End of epoch replay.
    ReplayDone = 0x04,
    /// Boot recovery sequence finished.
    BootDone = 0x05,
    /// Fsck started.
    FsckStarted = 0x06,
    /// Fsck finished (complete or partial).
    FsckDone = 0x07,
    /// A repair action was applied.
    RepairApplied = 0x08,
    /// Start of a numbered fsck phase.
    PhaseStart = 0x09,
    /// End of a numbered fsck phase.
    PhaseDone = 0x0A,
    /// Checkpoint saved.
    CheckpointSaved = 0x0B,
    /// Error detected (non-fatal).
    ErrorDetected = 0x0C,
    /// Warning (degraded state, but recoverable).
    Warning = 0x0D,
    /// External audit entry integrated.
    AuditIntegration = 0x0E,
    /// Custom category / future extension.
    Custom = 0xFF,
}

impl RecoveryLogCategory {
    /// Converts a raw byte into a known category (fallback = `Custom`).
    pub fn from_u8(v: u8) -> Self {
        match v {
            0x01 => Self::BootStart,
            0x02 => Self::SlotSelected,
            0x03 => Self::ReplayStart,
            0x04 => Self::ReplayDone,
            0x05 => Self::BootDone,
            0x06 => Self::FsckStarted,
            0x07 => Self::FsckDone,
            0x08 => Self::RepairApplied,
            0x09 => Self::PhaseStart,
            0x0A => Self::PhaseDone,
            0x0B => Self::CheckpointSaved,
            0x0C => Self::ErrorDetected,
            0x0D => Self::Warning,
            0x0E => Self::AuditIntegration,
            _ => Self::Custom,
        }
    }

    /// Returns `true` if the category indicates an anomaly.
    #[inline]
    pub fn is_error(&self) -> bool {
        matches!(self, Self::ErrorDetected)
    }

    /// Returns `true` if the category indicates a warning or error.
    #[inline]
    pub fn is_notable(&self) -> bool {
        matches!(self, Self::ErrorDetected | Self::Warning)
    }
}

// ── Log entry ────────────────────────────────────────────────────────────────

/// An immutable entry in the circular log.
///
/// Fixed size: 32 bytes (not on-disk `repr(C)` — runtime use only).
#[derive(Clone, Copy, Debug)]
pub struct RecoveryLogEntry {
    /// TSC timestamp (CPU ticks) of the event.
    pub tick: u64,
    /// Event category.
    pub category: RecoveryLogCategory,
    /// Numeric sub-code (interpretation depends on `category`).
    pub code: u8,
    /// Explicit padding for alignment.
    pub _pad: [u8; 6],
    /// Associated u64 payload (slot_id, epoch_id, count, etc.).
    pub data: u64,
    /// Optional extra data (e.g. partial blob_id).
    pub extra: [u8; 8],
}

impl RecoveryLogEntry {
    /// Zeroed entry (initialization value in the ring buffer).
    pub const fn zeroed() -> Self {
        Self {
            tick: 0,
            category: RecoveryLogCategory::Custom,
            code: 0,
            _pad: [0; 6],
            data: 0,
            extra: [0; 8],
        }
    }

    /// Builds a simple entry without extra data.
    pub fn new(tick: u64, category: RecoveryLogCategory, data: u64) -> Self {
        Self {
            tick,
            category,
            code: 0,
            _pad: [0; 6],
            data,
            extra: [0; 8],
        }
    }

    /// Builds an entry with sub-code and extra data.
    pub fn with_extra(
        tick: u64,
        category: RecoveryLogCategory,
        code: u8,
        data: u64,
        extra: [u8; 8],
    ) -> Self {
        Self {
            tick,
            category,
            code,
            _pad: [0; 6],
            data,
            extra,
        }
    }
}

// ── Ring buffer slot (UnsafeCell for static mutation) ────────────────────────

/// Single cell of the ring buffer.
struct LogSlot(core::cell::UnsafeCell<RecoveryLogEntry>);

impl LogSlot {
    const fn new() -> Self {
        Self(core::cell::UnsafeCell::new(RecoveryLogEntry::zeroed()))
    }

    /// Atomic write (sequencing is ensured by `head` fetch_add).
    ///
    /// # Safety
    /// Caller must have reserved the slot via `head.fetch_add`.
    unsafe fn write(&self, entry: RecoveryLogEntry) {
        self.0.get().write(entry);
    }

    /// Diagnostic read (no full SMP consistency guarantee).
    unsafe fn read(&self) -> RecoveryLogEntry {
        self.0.get().read()
    }
}

// SAFETY: access controlled by the atomic index `head` (monotonic sequence).
unsafe impl Sync for LogSlot {}

// ── Main structure ───────────────────────────────────────────────────────────

/// Lock-free circular log of recovery events.
///
/// - Fixed capacity: `RECOVERY_LOG_CAPACITY` entries.
/// - Lock-free write via `head.fetch_add`.
/// - Lock-free diagnostic read.
pub struct RecoveryLog {
    /// Static slot array.
    ring: [LogSlot; RECOVERY_LOG_CAPACITY],
    /// Monotonically advancing write index.
    head: AtomicU64,
    /// Total number of entries written (wraps included).
    total: AtomicU64,
    /// Count of `ErrorDetected` entries.
    error_count: AtomicUsize,
    /// Count of notable entries (errors + warnings).
    notable_count: AtomicUsize,
}

impl RecoveryLog {
    /// Builds an empty log (usable in a `static`).
    pub const fn new_const() -> Self {
        // Zero-initialize the slot array.
        const SLOT: LogSlot = LogSlot::new();
        Self {
            ring: [SLOT; RECOVERY_LOG_CAPACITY],
            head: AtomicU64::new(0),
            total: AtomicU64::new(0),
            error_count: AtomicUsize::new(0),
            notable_count: AtomicUsize::new(0),
        }
    }

    // ── Write ────────────────────────────────────────────────────────────────

    /// Writes an entry into the circular log.
    ///
    /// Thread-safe, lock-free. The oldest entry is overwritten when the
    /// buffer is full (ring behavior).
    pub fn push(&self, entry: RecoveryLogEntry) {
        // Reserve a slot via the monotonic index.
        let idx = self.head.fetch_add(1, Ordering::Relaxed) as usize & CAPACITY_MASK;

        // SAFETY: idx is in [0, CAPACITY_MASK] due to masking.
        unsafe {
            self.ring[idx].write(entry);
        }

        self.total.fetch_add(1, Ordering::Relaxed);

        if entry.category.is_error() {
            self.error_count.fetch_add(1, Ordering::Relaxed);
        }
        if entry.category.is_notable() {
            self.notable_count.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Shortcut: logs a simple event with the current tick.
    pub fn log(&self, category: RecoveryLogCategory, data: u64) {
        let tick = crate::arch::time::read_ticks();
        self.push(RecoveryLogEntry::new(tick, category, data));
    }

    /// Shortcut: logs boot start.
    pub fn log_boot_start(&self) {
        self.log(RecoveryLogCategory::BootStart, 0);
    }

    /// Shortcut: logs boot done.
    pub fn log_boot_done(&self) {
        self.log(RecoveryLogCategory::BootDone, 0);
    }

    /// Shortcut: logs slot selection.
    pub fn log_slot_selected(&self, slot_id: u8) {
        self.log(RecoveryLogCategory::SlotSelected, slot_id as u64);
    }

    /// Shortcut: logs replay start.
    pub fn log_replay_start(&self, epoch_id: u64) {
        self.log(RecoveryLogCategory::ReplayStart, epoch_id);
    }

    /// Shortcut: logs replay completion.
    pub fn log_replay_done(&self, n_replayed: u32) {
        self.log(RecoveryLogCategory::ReplayDone, n_replayed as u64);
    }

    /// Shortcut: logs fsck start.
    pub fn log_fsck_started(&self) {
        self.log(RecoveryLogCategory::FsckStarted, 0);
    }

    /// Shortcut: logs fsck completion.
    pub fn log_fsck_done(&self, total_errors: u32) {
        self.log(RecoveryLogCategory::FsckDone, total_errors as u64);
    }

    /// Shortcut: logs the start of an fsck phase.
    pub fn log_phase_start(&self, phase: u8) {
        self.log(RecoveryLogCategory::PhaseStart, phase as u64);
    }

    /// Shortcut: logs the completion of an fsck phase.
    pub fn log_phase_done(&self, phase: u8, errors: u32) {
        let tick = crate::arch::time::read_ticks();
        let entry = RecoveryLogEntry::with_extra(
            tick,
            RecoveryLogCategory::PhaseDone,
            phase,
            errors as u64,
            [0; 8],
        );
        self.push(entry);
    }

    /// Shortcut: logs an applied repair.
    pub fn log_repair_applied(&self, repair_code: u32, target_id: u64) {
        let tick = crate::arch::time::read_ticks();
        let entry =
            RecoveryLogEntry::with_extra(tick, RecoveryLogCategory::RepairApplied, 0, target_id, {
                let mut e = [0u8; 8];
                e[0..4].copy_from_slice(&repair_code.to_le_bytes());
                e
            });
        self.push(entry);
    }

    /// Shortcut: logs a detected error.
    pub fn log_error(&self, error_code: u8, context: u64) {
        let tick = crate::arch::time::read_ticks();
        let entry = RecoveryLogEntry::with_extra(
            tick,
            RecoveryLogCategory::ErrorDetected,
            error_code,
            context,
            [0; 8],
        );
        self.push(entry);
    }

    /// Shortcut: logs a warning.
    pub fn log_warning(&self, code: u8, context: u64) {
        let tick = crate::arch::time::read_ticks();
        let entry =
            RecoveryLogEntry::with_extra(tick, RecoveryLogCategory::Warning, code, context, [0; 8]);
        self.push(entry);
    }

    /// Shortcut: logs saving a checkpoint.
    pub fn log_checkpoint_saved(&self, checkpoint_id: u64) {
        self.log(RecoveryLogCategory::CheckpointSaved, checkpoint_id);
    }

    // ── Read ─────────────────────────────────────────────────────────────────

    /// Returns the total number of entries written (may exceed capacity).
    #[inline]
    pub fn total_written(&self) -> u64 {
        self.total.load(Ordering::Relaxed)
    }

    /// Returns the number of entries currently in the ring (≤ capacity).
    #[inline]
    pub fn len(&self) -> usize {
        let t = self.total.load(Ordering::Relaxed) as usize;
        t.min(RECOVERY_LOG_CAPACITY)
    }

    /// Returns `true` if no entries have been written.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.total.load(Ordering::Relaxed) == 0
    }

    /// Number of recorded `ErrorDetected` entries.
    #[inline]
    pub fn error_count(&self) -> usize {
        self.error_count.load(Ordering::Relaxed)
    }

    /// Number of notable entries (errors + warnings).
    #[inline]
    pub fn notable_count(&self) -> usize {
        self.notable_count.load(Ordering::Relaxed)
    }

    /// Reads the `n` most recent entries.
    ///
    /// # Rule OOM-02
    /// `try_reserve` before every push into the result `Vec`.
    ///
    /// # Returns
    /// `Vec` of entries from oldest to newest among the last `n`.
    /// Returns `ExofsError::NoMemory` if allocation fails.
    pub fn read_recent(&self, n: usize) -> ExofsResult<Vec<RecoveryLogEntry>> {
        let n = n.min(RECOVERY_LOG_CAPACITY);
        let total = self.total.load(Ordering::Relaxed) as usize;
        let n = n.min(total);

        let mut out = Vec::new();
        out.try_reserve(n).map_err(|_| ExofsError::NoMemory)?;

        let head = self.head.load(Ordering::Relaxed) as usize;

        for i in 0..n {
            // Slot index: walk backward from head - n + i.
            let slot_idx = head.wrapping_sub(n).wrapping_add(i) & CAPACITY_MASK;
            // SAFETY: slot_idx is in [0, CAPACITY_MASK].
            let entry = unsafe { self.ring[slot_idx].read() };
            out.push(entry);
        }

        Ok(out)
    }

    /// Reads all entries present in the ring (contiguity not guaranteed).
    ///
    /// Returns `ExofsError::NoMemory` if allocation fails.
    pub fn read_all(&self) -> ExofsResult<Vec<RecoveryLogEntry>> {
        self.read_recent(RECOVERY_LOG_CAPACITY)
    }

    /// Reads entries of the specified category among the last `n`.
    ///
    /// Returns `ExofsError::NoMemory` if allocation fails.
    pub fn read_by_category(
        &self,
        category: RecoveryLogCategory,
        n: usize,
    ) -> ExofsResult<Vec<RecoveryLogEntry>> {
        let all = self.read_recent(n)?;
        let mut filtered = Vec::new();
        for entry in &all {
            if entry.category as u8 == category as u8 {
                filtered.try_reserve(1).map_err(|_| ExofsError::NoMemory)?;
                filtered.push(*entry);
            }
        }
        Ok(filtered)
    }

    /// Reads the last `n` notable entries (errors + warnings).
    ///
    /// Returns `ExofsError::NoMemory` if allocation fails.
    pub fn read_notable(&self, n: usize) -> ExofsResult<Vec<RecoveryLogEntry>> {
        let all = self.read_recent(n.min(RECOVERY_LOG_CAPACITY))?;
        let mut notable = Vec::new();
        for entry in &all {
            if entry.category.is_notable() {
                notable.try_reserve(1).map_err(|_| ExofsError::NoMemory)?;
                notable.push(*entry);
            }
        }
        Ok(notable)
    }

    // ── Reset ────────────────────────────────────────────────────────────────

    /// Resets the log to zero (clears counters; ring data remains in memory
    /// but will no longer be accessible via `read_recent`).
    ///
    /// # Safety
    /// Must only be called during an exclusive init phase.
    pub fn clear(&self) {
        self.head.store(0, Ordering::SeqCst);
        self.total.store(0, Ordering::SeqCst);
        self.error_count.store(0, Ordering::SeqCst);
        self.notable_count.store(0, Ordering::SeqCst);
    }

    // ── Diagnostics ──────────────────────────────────────────────────────────

    /// Returns a diagnostic snapshot of the log.
    pub fn diagnostic(&self) -> RecoveryLogDiagnostic {
        RecoveryLogDiagnostic {
            capacity: RECOVERY_LOG_CAPACITY,
            total_written: self.total_written(),
            current_len: self.len(),
            error_count: self.error_count(),
            notable_count: self.notable_count(),
        }
    }
}

// ── Diagnostic snapshot ──────────────────────────────────────────────────────

/// Diagnostic view of the recovery log.
#[derive(Clone, Copy, Debug)]
pub struct RecoveryLogDiagnostic {
    /// Maximum capacity of the ring buffer.
    pub capacity: usize,
    /// Total number of entries written (may exceed `capacity`).
    pub total_written: u64,
    /// Number of entries currently accessible in the ring.
    pub current_len: usize,
    /// Number of `ErrorDetected` entries.
    pub error_count: usize,
    /// Number of notable entries (errors + warnings).
    pub notable_count: usize,
}

// ── Compat: legacy log_event wrapper ─────────────────────────────────────────

/// Legacy events used by boot_recovery (compatibility).
#[derive(Clone, Copy, Debug)]
pub enum RecoveryEvent {
    BootStart,
    SlotSelected(crate::fs::exofs::recovery::slot_recovery::SlotId),
    ReplayStart,
    ReplayDone,
    BootDone,
    FsckStarted,
    FsckDone,
    RepairApplied(u32),
    RecoveryModuleLoaded,
    RecoveryModuleUnloaded,
    RepairStarted,
}

impl RecoveryLog {
    /// Legacy compatibility: translates `RecoveryEvent` into a structured entry.
    pub fn log_event(&self, event: RecoveryEvent) {
        match event {
            RecoveryEvent::BootStart => self.log_boot_start(),
            RecoveryEvent::SlotSelected(s) => self.log_slot_selected(s.0),
            RecoveryEvent::ReplayStart => self.log(RecoveryLogCategory::ReplayStart, 0),
            RecoveryEvent::ReplayDone => self.log(RecoveryLogCategory::ReplayDone, 0),
            RecoveryEvent::BootDone => self.log_boot_done(),
            RecoveryEvent::FsckStarted => self.log_fsck_started(),
            RecoveryEvent::FsckDone => self.log_fsck_done(0),
            RecoveryEvent::RepairApplied(n) => self.log_repair_applied(n, 0),
            RecoveryEvent::RecoveryModuleLoaded => self.log(RecoveryLogCategory::BootStart, 0),
            RecoveryEvent::RecoveryModuleUnloaded => self.log(RecoveryLogCategory::BootDone, 0),
            RecoveryEvent::RepairStarted => self.log(RecoveryLogCategory::RepairApplied, 0),
        }
    }
}

// ── Unit tests (cfg(test)) ───────────────────────────────────────────────────

#[cfg(test)]
use crate::fs::exofs::test_support::TestUnwrapExt;
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_log_push_and_read() {
        let log = RecoveryLog::new_const();
        assert!(log.is_empty());
        log.log(RecoveryLogCategory::BootStart, 42);
        assert_eq!(log.len(), 1);
        assert_eq!(log.total_written(), 1);
        let entries = log.read_recent(10).test_unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(
            entries[0].category as u8,
            RecoveryLogCategory::BootStart as u8
        );
        assert_eq!(entries[0].data, 42);
    }

    #[test]
    fn test_error_counting() {
        let log = RecoveryLog::new_const();
        log.log_error(0x01, 0xDEAD);
        assert_eq!(log.error_count(), 1);
        log.log_warning(0x02, 0);
        assert_eq!(log.notable_count(), 2);
    }

    #[test]
    fn test_ring_wrap() {
        let log = RecoveryLog::new_const();
        for i in 0..(RECOVERY_LOG_CAPACITY + 10) {
            log.log(RecoveryLogCategory::Custom, i as u64);
        }
        assert_eq!(log.len(), RECOVERY_LOG_CAPACITY);
        assert_eq!(log.total_written(), (RECOVERY_LOG_CAPACITY + 10) as u64);
    }

    #[test]
    fn test_clear() {
        let log = RecoveryLog::new_const();
        log.log(RecoveryLogCategory::BootStart, 0);
        log.clear();
        assert!(log.is_empty());
    }
}
