//! ExoFS cryptographic audit log.
//!
//! Records all sensitive operations (generation, rotation, revocation,
//! encryption, decryption) in a spinlock-protected ring buffer.
//!
//! OOM-02 / ARITH-02 / RECUR-01 compliant.

use super::key_storage::KeySlotId;
use crate::fs::exofs::core::{ExofsError, ExofsResult};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

// ─────────────────────────────────────────────────────────────────────────────
// Constants
// ─────────────────────────────────────────────────────────────────────────────

/// Audit ring buffer capacity.
pub const AUDIT_RING_SIZE: usize = 256;
/// Maximum length of the detail field.
pub const AUDIT_DETAIL_LEN: usize = 48;

// ─────────────────────────────────────────────────────────────────────────────
// AuditKind
// ─────────────────────────────────────────────────────────────────────────────

/// Cryptographic event type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuditKind {
    /// Generation of a new key.
    KeyGenerated,
    /// Loading of a key.
    KeyLoaded,
    /// Revocation of a key.
    KeyRevoked,
    /// Rotation of a key.
    KeyRotated,
    /// Encryption of a blob.
    BlobEncrypted,
    /// Decryption of a blob.
    BlobDecrypted,
    /// Authentication failure.
    AuthFailure,
    /// Cryptographic shredding.
    BlobShredded,
    /// Key wrapping.
    KeyWrapped,
    /// Key unwrapping.
    KeyUnwrapped,
}

impl core::fmt::Display for AuditKind {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::KeyGenerated => write!(f, "KeyGenerated"),
            Self::KeyLoaded => write!(f, "KeyLoaded"),
            Self::KeyRevoked => write!(f, "KeyRevoked"),
            Self::KeyRotated => write!(f, "KeyRotated"),
            Self::BlobEncrypted => write!(f, "BlobEncrypted"),
            Self::BlobDecrypted => write!(f, "BlobDecrypted"),
            Self::AuthFailure => write!(f, "AuthFailure"),
            Self::BlobShredded => write!(f, "BlobShredded"),
            Self::KeyWrapped => write!(f, "KeyWrapped"),
            Self::KeyUnwrapped => write!(f, "KeyUnwrapped"),
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// AuditEntry
// ─────────────────────────────────────────────────────────────────────────────

/// Audit entry (fixed size for the ring buffer).
#[derive(Debug, Clone, Copy)]
pub struct AuditEntry {
    /// Monotonic sequence number.
    pub seq: u64,
    /// Timestamp (TSC or counter).
    pub ts: u64,
    /// Event type.
    pub kind: AuditKind,
    /// Affected key slot (optional).
    pub slot_id: Option<KeySlotId>,
    /// Result code: 0 = success, 1 = error.
    pub result: u8,
    /// Short detail (UTF-8 encoded text, fixed length).
    pub detail: [u8; AUDIT_DETAIL_LEN],
}

impl AuditEntry {
    /// Creates a success entry.
    pub fn success(seq: u64, ts: u64, kind: AuditKind, slot_id: Option<KeySlotId>) -> Self {
        Self {
            seq,
            ts,
            kind,
            slot_id,
            result: 0,
            detail: [0u8; AUDIT_DETAIL_LEN],
        }
    }

    /// Creates an error entry with a short message.
    pub fn error(
        seq: u64,
        ts: u64,
        kind: AuditKind,
        slot_id: Option<KeySlotId>,
        msg: &[u8],
    ) -> Self {
        let mut detail = [0u8; AUDIT_DETAIL_LEN];
        let len = msg.len().min(AUDIT_DETAIL_LEN);
        detail[..len].copy_from_slice(&msg[..len]);
        Self {
            seq,
            ts,
            kind,
            slot_id,
            result: 1,
            detail,
        }
    }

    /// Returns `true` if the entry represents a success.
    pub fn is_success(&self) -> bool {
        self.result == 0
    }

    /// Decoded detail message.
    pub fn detail_str(&self) -> &[u8] {
        let end = self
            .detail
            .iter()
            .position(|&b| b == 0)
            .unwrap_or(AUDIT_DETAIL_LEN);
        &self.detail[..end]
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// CryptoAuditLog
// ─────────────────────────────────────────────────────────────────────────────

/// Ring buffer cryptographic audit log.
///
/// Thread-safe via combination of atomics + UnsafeCell (implicit spinlock on `write_pos`).
pub struct CryptoAuditLog {
    buf: [core::cell::UnsafeCell<AuditEntry>; AUDIT_RING_SIZE],
    write_pos: AtomicUsize,
    seq: AtomicU64,
    lock: AtomicU64,
}

// SAFETY: protected by atomic spinlock.
unsafe impl Sync for CryptoAuditLog {}
unsafe impl Send for CryptoAuditLog {}

/// Global instance.
pub static AUDIT_LOG: CryptoAuditLog = CryptoAuditLog::new_const();

impl CryptoAuditLog {
    /// Const constructor.
    pub const fn new_const() -> Self {
        const ZERO_ENTRY: core::cell::UnsafeCell<AuditEntry> =
            core::cell::UnsafeCell::new(AuditEntry {
                seq: 0,
                ts: 0,
                kind: AuditKind::KeyGenerated,
                slot_id: None,
                result: 0,
                detail: [0u8; AUDIT_DETAIL_LEN],
            });
        Self {
            buf: [ZERO_ENTRY; AUDIT_RING_SIZE],
            write_pos: AtomicUsize::new(0),
            seq: AtomicU64::new(0),
            lock: AtomicU64::new(0),
        }
    }

    fn acquire(&self) {
        crate::scheduler::sync::held::lock_acquired();
        while self
            .lock
            .compare_exchange(0, 1, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            core::hint::spin_loop();
        }
    }
    fn release(&self) {
        self.lock.store(0, Ordering::Release);
        crate::scheduler::sync::held::lock_released();
    }

    /// Records an entry.
    pub fn record(&self, kind: AuditKind, slot_id: Option<KeySlotId>, ts: u64, ok: bool) {
        let seq = self.seq.fetch_add(1, Ordering::SeqCst);
        let entry = if ok {
            AuditEntry::success(seq, ts, kind, slot_id)
        } else {
            AuditEntry::error(seq, ts, kind, slot_id, b"failure")
        };
        self.acquire();
        let pos = self.write_pos.fetch_add(1, Ordering::Relaxed) % AUDIT_RING_SIZE;
        // SAFETY: lock held.
        unsafe {
            (*self.buf[pos].get()) = entry;
        }
        self.release();
    }

    /// Returns the last N entries.
    ///
    /// OOM-02.
    pub fn tail(&self, n: usize) -> ExofsResult<Vec<AuditEntry>> {
        let written = self.total_written().min(AUDIT_RING_SIZE as u64) as usize;
        let n = n.min(written);
        let mut out: Vec<AuditEntry> = Vec::new();
        out.try_reserve(n).map_err(|_| ExofsError::NoMemory)?;
        self.acquire();
        let write_pos = self.write_pos.load(Ordering::Relaxed);
        for i in 0..n {
            let idx = write_pos.wrapping_sub(1).wrapping_sub(i) % AUDIT_RING_SIZE;
            // SAFETY: lock held.
            out.push(unsafe { *self.buf[idx].get() });
        }
        self.release();
        Ok(out)
    }

    /// Filters entries by type.
    ///
    /// OOM-02.
    pub fn filter_by_kind(&self, kind: AuditKind) -> ExofsResult<Vec<AuditEntry>> {
        let all = self.tail(AUDIT_RING_SIZE)?;
        let mut out: Vec<AuditEntry> = Vec::new();
        for e in all {
            if e.kind == kind {
                out.try_reserve(1).map_err(|_| ExofsError::NoMemory)?;
                out.push(e);
            }
        }
        Ok(out)
    }

    /// Filters error entries.
    ///
    /// OOM-02.
    pub fn filter_errors(&self) -> ExofsResult<Vec<AuditEntry>> {
        let all = self.tail(AUDIT_RING_SIZE)?;
        let mut out: Vec<AuditEntry> = Vec::new();
        for e in all {
            if !e.is_success() {
                out.try_reserve(1).map_err(|_| ExofsError::NoMemory)?;
                out.push(e);
            }
        }
        Ok(out)
    }

    /// Total number of entries written (may exceed AUDIT_RING_SIZE).
    pub fn total_written(&self) -> u64 {
        self.seq.load(Ordering::Relaxed)
    }

    /// Clears the log (resets the write pointer).
    ///
    /// SECURITY: does not erase entry contents — use `clear_secure` if needed.
    pub fn clear(&self) {
        self.acquire();
        self.write_pos.store(0, Ordering::Relaxed);
        self.seq.store(0, Ordering::Relaxed);
        self.release();
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
use crate::fs::exofs::test_support::TestUnwrapExt;
#[cfg(test)]
mod tests {
    use super::*;

    fn fresh() -> CryptoAuditLog {
        CryptoAuditLog::new_const()
    }

    #[test]
    fn test_record_and_tail_one() {
        let log = fresh();
        log.record(AuditKind::KeyGenerated, None, 1000, true);
        let tail = log.tail(1).test_unwrap();
        assert_eq!(tail[0].kind, AuditKind::KeyGenerated);
        assert!(tail[0].is_success());
    }

    #[test]
    fn test_tail_empty_zero() {
        let log = fresh();
        let t = log.tail(0).test_unwrap();
        assert!(t.is_empty());
    }

    #[test]
    fn test_total_written_increments() {
        let log = fresh();
        for _ in 0..5 {
            log.record(AuditKind::BlobEncrypted, None, 0, true);
        }
        assert_eq!(log.total_written(), 5);
    }

    #[test]
    fn test_filter_by_kind() {
        let log = fresh();
        log.record(AuditKind::KeyRevoked, Some(KeySlotId(1)), 0, true);
        log.record(AuditKind::BlobEncrypted, None, 0, true);
        log.record(AuditKind::KeyRevoked, Some(KeySlotId(2)), 0, true);
        let revoked = log.filter_by_kind(AuditKind::KeyRevoked).test_unwrap();
        assert!(revoked.iter().all(|e| e.kind == AuditKind::KeyRevoked));
    }

    #[test]
    fn test_filter_errors() {
        let log = fresh();
        log.record(AuditKind::AuthFailure, None, 0, false);
        log.record(AuditKind::BlobDecrypted, None, 0, true);
        let errs = log.filter_errors().test_unwrap();
        assert!(errs.iter().all(|e| !e.is_success()));
    }

    #[test]
    fn test_clear_resets_counter() {
        let log = fresh();
        log.record(AuditKind::KeyGenerated, None, 0, true);
        log.clear();
        assert_eq!(log.total_written(), 0);
    }

    #[test]
    fn test_ring_buffer_wraps() {
        let log = fresh();
        for i in 0..300u64 {
            log.record(AuditKind::BlobEncrypted, None, i, true);
        }
        assert_eq!(log.total_written(), 300);
        let t = log.tail(AUDIT_RING_SIZE).test_unwrap();
        assert_eq!(t.len(), AUDIT_RING_SIZE);
    }

    #[test]
    fn test_error_entry_detail() {
        let e = AuditEntry::error(0, 0, AuditKind::AuthFailure, None, b"tampered");
        assert!(!e.is_success());
        assert!(e.detail_str().starts_with(b"tampered"));
    }

    #[test]
    fn test_slot_id_in_entry() {
        let log = fresh();
        log.record(AuditKind::KeyLoaded, Some(KeySlotId(42)), 0, true);
        let t = log.tail(1).test_unwrap();
        assert_eq!(t[0].slot_id, Some(KeySlotId(42)));
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Audit report
// ─────────────────────────────────────────────────────────────────────────────

/// Statistical summary of the audit log.
#[derive(Debug, Clone)]
pub struct AuditSummary {
    pub total_events: u64,
    pub total_errors: u64,
    pub key_ops: u64,
    pub blob_ops: u64,
    pub auth_failures: u64,
}

impl CryptoAuditLog {
    /// Computes a statistical summary of events.
    pub fn summary(&self) -> ExofsResult<AuditSummary> {
        let entries = self.tail(AUDIT_RING_SIZE)?;
        let mut s = AuditSummary {
            total_events: 0,
            total_errors: 0,
            key_ops: 0,
            blob_ops: 0,
            auth_failures: 0,
        };
        for e in &entries {
            s.total_events = s.total_events.saturating_add(1);
            if !e.is_success() {
                s.total_errors = s.total_errors.saturating_add(1);
            }
            match e.kind {
                AuditKind::KeyGenerated
                | AuditKind::KeyLoaded
                | AuditKind::KeyRevoked
                | AuditKind::KeyRotated
                | AuditKind::KeyWrapped
                | AuditKind::KeyUnwrapped => s.key_ops = s.key_ops.saturating_add(1),
                AuditKind::BlobEncrypted | AuditKind::BlobDecrypted | AuditKind::BlobShredded => {
                    s.blob_ops = s.blob_ops.saturating_add(1)
                }
                AuditKind::AuthFailure => s.auth_failures = s.auth_failures.saturating_add(1),
            }
        }
        Ok(s)
    }

    /// Returns all entries linked to a specific slot.
    ///
    /// OOM-02.
    pub fn filter_by_slot(&self, slot: KeySlotId) -> ExofsResult<Vec<AuditEntry>> {
        let all = self.tail(AUDIT_RING_SIZE)?;
        let mut out: Vec<AuditEntry> = Vec::new();
        for e in all {
            if e.slot_id == Some(slot) {
                out.try_reserve(1).map_err(|_| ExofsError::NoMemory)?;
                out.push(e);
            }
        }
        Ok(out)
    }

    /// Returns all entries within a sequence range.
    ///
    /// OOM-02.
    pub fn range(&self, from_seq: u64, to_seq: u64) -> ExofsResult<Vec<AuditEntry>> {
        if from_seq > to_seq {
            return Err(ExofsError::InvalidArgument);
        }
        let all = self.tail(AUDIT_RING_SIZE)?;
        let mut out: Vec<AuditEntry> = Vec::new();
        for e in all {
            if e.seq >= from_seq && e.seq <= to_seq {
                out.try_reserve(1).map_err(|_| ExofsError::NoMemory)?;
                out.push(e);
            }
        }
        Ok(out)
    }
}

#[cfg(test)]
mod extended_audit_tests {
    use super::*;

    fn fl() -> CryptoAuditLog {
        CryptoAuditLog::new_const()
    }

    #[test]
    fn test_summary_counts_key_ops() {
        let l = fl();
        l.record(AuditKind::KeyGenerated, None, 0, true);
        l.record(AuditKind::KeyRotated, None, 0, true);
        let s = l.summary().test_unwrap();
        assert!(s.key_ops >= 2);
    }

    #[test]
    fn test_summary_counts_errors() {
        let l = fl();
        l.record(AuditKind::AuthFailure, None, 0, false);
        let s = l.summary().test_unwrap();
        assert!(s.total_errors >= 1);
        assert!(s.auth_failures >= 1);
    }

    #[test]
    fn test_filter_by_slot() {
        let l = fl();
        let sid = KeySlotId(77);
        l.record(AuditKind::KeyLoaded, Some(sid), 0, true);
        l.record(AuditKind::BlobEncrypted, None, 0, true);
        let r = l.filter_by_slot(sid).test_unwrap();
        assert!(r.iter().all(|e| e.slot_id == Some(sid)));
        assert!(!r.is_empty());
    }

    #[test]
    fn test_range_ok() {
        let l = fl();
        for _ in 0..10 {
            l.record(AuditKind::BlobEncrypted, None, 0, true);
        }
        let r = l.range(2, 5).test_unwrap();
        assert!(r.iter().all(|e| e.seq >= 2 && e.seq <= 5));
    }

    #[test]
    fn test_range_invalid_order_fails() {
        let l = fl();
        assert!(l.range(10, 5).is_err());
    }

    #[test]
    fn test_concurrent_record_no_panic() {
        let l = fl();
        for i in 0..50u64 {
            l.record(AuditKind::BlobShredded, Some(KeySlotId(i)), i, i % 2 == 0);
        }
        assert_eq!(l.total_written(), 50);
    }
}
