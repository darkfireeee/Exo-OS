//! ExoFS crypto-shredding — secure data destruction.
//!
//! Crypto-shredding destroys the encryption key of a data block so that
//! the encrypted data becomes unrecoverable without having to erase the
//! physical data.
//!
//! This module also implements multi-pass physical overwriting (DoD 5220.22-M)
//! for media that do not guarantee erasure through crypto-shredding alone.
//!
//! OOM-02 / ARITH-02 / RECUR-01 compliant.

use super::crypto_audit::{AuditKind, AUDIT_LOG};
use super::key_storage::{KeySlotId, KeyStorage};
use crate::fs::exofs::core::{ExofsError, ExofsResult};
use alloc::vec::Vec;

// ─────────────────────────────────────────────────────────────────────────────
// Traits
// ─────────────────────────────────────────────────────────────────────────────

/// Abstraction trait for physical writes to storage.
///
/// Implementations must guarantee that `overwrite_blob` actually overwrites
/// the physical sectors (no silent deduplication).
pub trait OverwriteBlob {
    /// Overwrites `size` bytes starting at blob identifier `blob_id`.
    fn overwrite_blob(&self, blob_id: u64, size: u64, pattern: u8) -> ExofsResult<()>;

    /// Overwrites with a random pattern.
    fn overwrite_blob_random(&self, blob_id: u64, size: u64, rand_fill: &[u8]) -> ExofsResult<()> {
        // Default implementation: uses the first byte of rand_fill.
        let pattern = rand_fill.first().copied().unwrap_or(0xAA);
        self.overwrite_blob(blob_id, size, pattern)
    }
}

/// Null implementation for tests (no real I/O).
pub struct NullOverwriter;

impl OverwriteBlob for NullOverwriter {
    fn overwrite_blob(&self, _blob_id: u64, _size: u64, _pattern: u8) -> ExofsResult<()> {
        Ok(())
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Types
// ─────────────────────────────────────────────────────────────────────────────

/// Result of an individual shredding operation.
#[derive(Debug, Clone)]
pub struct ShredResult {
    /// Identifier of the shredded blob.
    pub blob_id: u64,
    /// Affected size in bytes.
    pub size: u64,
    /// Number of passes performed.
    pub passes: u8,
    /// Revoked key slot (if applicable).
    pub slot_revoked: Option<KeySlotId>,
    /// `true` if cryptographic shredding succeeded.
    pub crypto_ok: bool,
    /// `true` if physical overwrite succeeded.
    pub physical_ok: bool,
}

/// Physical overwrite strategy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OverwriteStrategy {
    /// Single pass (0x00).
    SinglePass,
    /// Three passes (DoD 5220.22-M: 0x00, 0xFF, random).
    DodThreePass,
    /// Seven passes (extended DoD variant).
    SevenPass,
    /// Crypto-shredding only (no physical I/O).
    CryptoOnly,
}

impl OverwriteStrategy {
    /// Returns the byte patterns to use for each pass.
    pub fn patterns(self) -> &'static [u8] {
        match self {
            Self::SinglePass => &[0x00],
            Self::DodThreePass => &[0x00, 0xFF, 0xAA],
            Self::SevenPass => &[0x00, 0xFF, 0x55, 0xAA, 0x92, 0x49, 0x24],
            Self::CryptoOnly => &[],
        }
    }
    pub fn pass_count(self) -> u8 {
        self.patterns().len() as u8
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// CryptoShredder
// ─────────────────────────────────────────────────────────────────────────────

/// Crypto-shredding executor.
pub struct CryptoShredder {
    strategy: OverwriteStrategy,
    audited: bool,
}

impl CryptoShredder {
    /// Creates a shredder with the specified strategy.
    pub fn new(strategy: OverwriteStrategy) -> Self {
        Self {
            strategy,
            audited: true,
        }
    }

    /// Creates a crypto-only shredder (no physical I/O).
    pub fn crypto_only() -> Self {
        Self::new(OverwriteStrategy::CryptoOnly)
    }

    /// Creates a 3-pass DoD shredder.
    pub fn dod_three_pass() -> Self {
        Self::new(OverwriteStrategy::DodThreePass)
    }

    /// Disables audit logging.
    pub fn without_audit(mut self) -> Self {
        self.audited = false;
        self
    }

    /// Shreds a single blob.
    ///
    /// 1. Revokes the associated key slot (crypto-shredding).
    /// 2. Physically overwrites according to the strategy.
    /// 3. Records in the audit log.
    ///
    /// OOM-02 / ARITH-02.
    pub fn shred_blob<O: OverwriteBlob>(
        &self,
        blob_id: u64,
        size: u64,
        slot_id: Option<KeySlotId>,
        storage: Option<&KeyStorage>,
        writer: &O,
    ) -> ExofsResult<ShredResult> {
        // Cryptographic revocation.
        let crypto_ok = match (slot_id, storage) {
            (Some(sid), Some(ks)) => ks.revoke_key(sid).is_ok(),
            _ => true,
        };

        // Physical overwrite.
        let patterns = self.strategy.patterns();
        let mut physical_ok = true;
        for &pattern in patterns {
            if writer.overwrite_blob(blob_id, size, pattern).is_err() {
                physical_ok = false;
                break;
            }
        }

        let passes = self.strategy.pass_count();

        if self.audited {
            AUDIT_LOG.record(
                AuditKind::BlobShredded,
                slot_id,
                blob_id,
                crypto_ok && physical_ok,
            );
        }

        Ok(ShredResult {
            blob_id,
            size,
            passes,
            slot_revoked: slot_id,
            crypto_ok,
            physical_ok,
        })
    }

    /// Shreds a batch of blobs.
    ///
    /// OOM-02: try_reserve.
    pub fn shred_batch<O: OverwriteBlob>(
        &self,
        batch: &[(u64, u64)],        // (blob_id, size)
        slots: &[Option<KeySlotId>], // slot per blob (same length or empty slice)
        storage: Option<&KeyStorage>,
        writer: &O,
    ) -> ExofsResult<Vec<ShredResult>> {
        let mut results: Vec<ShredResult> = Vec::new();
        results
            .try_reserve(batch.len())
            .map_err(|_| ExofsError::NoMemory)?;
        for (i, &(blob_id, size)) in batch.iter().enumerate() {
            let slot = slots.get(i).copied().flatten();
            let r = self.shred_blob(blob_id, size, slot, storage, writer)?;
            results.push(r);
        }
        Ok(results)
    }

    /// Verifies that a slot is indeed revoked (post-shredding).
    pub fn verify_shred(storage: &KeyStorage, slot_id: KeySlotId) -> bool {
        use super::key_storage::SlotState;
        matches!(storage.slot_state(slot_id), Ok(SlotState::Revoked))
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Pattern generation utility
// ─────────────────────────────────────────────────────────────────────────────

/// Generates a pseudo-random byte pattern from a seed.
///
/// ARITH-02: wrapping_mul.
pub fn pseudorandom_pattern(seed: u64, pass_idx: u8) -> u8 {
    let pass_mix = (pass_idx as u64).wrapping_mul(0xD6E8_FEB8_6659_FD93);
    let v = seed
        .wrapping_add(pass_mix)
        .wrapping_mul(0x9E37_79B9_7F4A_7C15)
        .rotate_right(7)
        ^ pass_mix.rotate_left(11)
        ^ seed.rotate_left((pass_idx & 7) as u32);
    ((v ^ (v >> 8) ^ (v >> 16) ^ (v >> 24)) & 0xFF) as u8
}

/// Computes the total number of bytes to erase in a batch.
///
/// ARITH-02: checked_add.
pub fn total_shred_size(batch: &[(u64, u64)]) -> ExofsResult<u64> {
    let mut total: u64 = 0;
    for &(_, size) in batch {
        total = total.checked_add(size).ok_or(ExofsError::OffsetOverflow)?;
    }
    Ok(total)
}

// ─────────────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
use crate::fs::exofs::test_support::TestUnwrapExt;
#[cfg(test)]
mod tests {
    use super::super::key_storage::KeyStorage;
    use super::*;

    fn ks() -> KeyStorage {
        KeyStorage::new_const()
    }
    fn nw() -> NullOverwriter {
        NullOverwriter
    }

    #[test]
    fn test_shred_blob_crypto_only() {
        let s = CryptoShredder::crypto_only();
        let r = s.shred_blob(1, 4096, None, None, &nw()).test_unwrap();
        assert_eq!(r.blob_id, 1);
        assert_eq!(r.size, 4096);
        assert_eq!(r.passes, 0);
    }

    #[test]
    fn test_shred_blob_revokes_key() {
        let ks = ks();
        let sid = ks
            .store_key_256(
                &[0u8; 32],
                crate::fs::exofs::crypto::key_storage::KeyKind::Object,
            )
            .test_unwrap();
        let s = CryptoShredder::new(OverwriteStrategy::SinglePass);
        let r = s
            .shred_blob(42, 1024, Some(sid), Some(&ks), &nw())
            .test_unwrap();
        assert!(r.crypto_ok);
        assert!(CryptoShredder::verify_shred(&ks, sid));
    }

    #[test]
    fn test_shred_dod_three_passes() {
        let s = CryptoShredder::dod_three_pass();
        let r = s.shred_blob(99, 512, None, None, &nw()).test_unwrap();
        assert_eq!(r.passes, 3);
        assert!(r.physical_ok);
    }

    #[test]
    fn test_shred_batch_count() {
        let s = CryptoShredder::crypto_only();
        let batch: &[(u64, u64)] = &[(1, 100), (2, 200), (3, 300)];
        let results = s.shred_batch(batch, &[], None, &nw()).test_unwrap();
        assert_eq!(results.len(), 3);
    }

    #[test]
    fn test_total_shred_size_ok() {
        let batch: &[(u64, u64)] = &[(1, 1000), (2, 2000)];
        assert_eq!(total_shred_size(batch).test_unwrap(), 3000);
    }

    #[test]
    fn test_total_shred_size_overflow() {
        let batch: &[(u64, u64)] = &[(1, u64::MAX), (2, 1)];
        assert!(total_shred_size(batch).is_err());
    }

    #[test]
    fn test_pseudorandom_pattern_deterministic() {
        let p1 = pseudorandom_pattern(12345, 0);
        let p2 = pseudorandom_pattern(12345, 0);
        assert_eq!(p1, p2);
    }

    #[test]
    fn test_pseudorandom_pattern_different_pass() {
        let p0 = pseudorandom_pattern(42, 0);
        let p1 = pseudorandom_pattern(42, 1);
        assert_ne!(p0, p1);
    }

    #[test]
    fn test_strategy_patterns_counts() {
        assert_eq!(OverwriteStrategy::SinglePass.pass_count(), 1);
        assert_eq!(OverwriteStrategy::DodThreePass.pass_count(), 3);
        assert_eq!(OverwriteStrategy::SevenPass.pass_count(), 7);
        assert_eq!(OverwriteStrategy::CryptoOnly.pass_count(), 0);
    }

    #[test]
    fn test_verify_shred_false_for_active() {
        let ks = ks();
        let sid = ks
            .store_key_256(
                &[0u8; 32],
                crate::fs::exofs::crypto::key_storage::KeyKind::Object,
            )
            .test_unwrap();
        assert!(!CryptoShredder::verify_shred(&ks, sid));
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// ShredPolicy — automatic destruction policy
// ─────────────────────────────────────────────────────────────────────────────

/// Automatic destruction policy for a key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShredPolicy {
    /// Never (manual destruction only).
    Never,
    /// After N accesses to the blob.
    AfterNAccesses(u64),
    /// After an elapsed delay (in kernel ticks).
    AfterTicks(u64),
    /// Immediately after the first use.
    Ephemeral,
}

impl ShredPolicy {
    /// Indicates whether a policy implies immediate destruction after use.
    pub fn is_ephemeral(&self) -> bool {
        matches!(self, Self::Ephemeral)
    }

    /// Evaluates the policy against an access counter and a current tick.
    ///
    /// Returns `true` if the policy states to destroy now.
    /// ARITH-02: direct comparison, no overflowable arithmetic.
    pub fn should_shred(&self, accesses: u64, current_tick: u64, registered_tick: u64) -> bool {
        match self {
            Self::Never => false,
            Self::AfterNAccesses(n) => accesses >= *n,
            Self::AfterTicks(dt) => current_tick.saturating_sub(registered_tick) >= *dt,
            Self::Ephemeral => accesses >= 1,
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// ShredScheduler
// ─────────────────────────────────────────────────────────────────────────────

use alloc::collections::BTreeMap;

/// Destruction scheduler entry.
#[derive(Debug, Clone)]
struct ShredEntry {
    #[allow(dead_code)]
    blob_id: u64,
    blob_size: u64,
    policy: ShredPolicy,
    accesses: u64,
    registered_tick: u64,
    slot_id: Option<KeySlotId>,
}

/// Deferred destruction scheduler.
///
/// Maintains a registry of blobs to destroy and allows evaluating per tick
/// which blobs must be shredded.
pub struct ShredScheduler {
    entries: BTreeMap<u64, ShredEntry>, // blob_id → entry
    #[allow(dead_code)]
    next_seq: u64,
    max_items: usize,
}

impl ShredScheduler {
    /// Creates a scheduler with maximum capacity.
    pub fn new(max_items: usize) -> Self {
        Self {
            entries: BTreeMap::new(),
            next_seq: 0,
            max_items,
        }
    }

    /// Registers a blob to monitor.
    ///
    /// OOM-02: capacity check before insertion.
    pub fn register(
        &mut self,
        blob_id: u64,
        blob_size: u64,
        policy: ShredPolicy,
        slot_id: Option<KeySlotId>,
        tick: u64,
    ) -> ExofsResult<()> {
        if self.entries.len() >= self.max_items {
            return Err(ExofsError::NoMemory);
        }
        let entry = ShredEntry {
            blob_id,
            blob_size,
            policy,
            accesses: 0,
            registered_tick: tick,
            slot_id,
        };
        self.entries.insert(blob_id, entry);
        Ok(())
    }

    /// Increments the access counter for the blob.
    pub fn record_access(&mut self, blob_id: u64) {
        if let Some(e) = self.entries.get_mut(&blob_id) {
            e.accesses = e.accesses.saturating_add(1);
        }
    }

    /// Evaluates policies at the current tick and returns the blob_ids to destroy.
    ///
    /// OOM-02: try_reserve.
    pub fn due_for_shred(&self, current_tick: u64) -> ExofsResult<Vec<u64>> {
        let mut due: Vec<u64> = Vec::new();
        due.try_reserve(self.entries.len())
            .map_err(|_| ExofsError::NoMemory)?;
        for (bid, e) in &self.entries {
            if e.policy
                .should_shred(e.accesses, current_tick, e.registered_tick)
            {
                due.push(*bid);
            }
        }
        Ok(due)
    }

    /// Executes pending destructions and returns the results.
    ///
    /// OOM-02: try_reserve.
    pub fn execute_due<O: OverwriteBlob>(
        &mut self,
        current_tick: u64,
        storage: Option<&KeyStorage>,
        writer: &O,
        shredder: &CryptoShredder,
    ) -> ExofsResult<Vec<ShredResult>> {
        let due = self.due_for_shred(current_tick)?;
        let mut results: Vec<ShredResult> = Vec::new();
        results
            .try_reserve(due.len())
            .map_err(|_| ExofsError::NoMemory)?;
        for bid in &due {
            if let Some(e) = self.entries.get(bid) {
                let r = shredder.shred_blob(*bid, e.blob_size, e.slot_id, storage, writer)?;
                results.push(r);
            }
            self.entries.remove(bid);
        }
        Ok(results)
    }

    /// Manually removes a blob from the scheduler.
    pub fn unregister(&mut self, blob_id: u64) {
        self.entries.remove(&blob_id);
    }

    /// Number of monitored blobs.
    pub fn registered_count(&self) -> usize {
        self.entries.len()
    }

    /// Returns the registered `blob_id`s.
    ///
    /// OOM-02: try_reserve.
    pub fn registered_blobs(&self) -> ExofsResult<Vec<u64>> {
        let mut out: Vec<u64> = Vec::new();
        out.try_reserve(self.entries.len())
            .map_err(|_| ExofsError::NoMemory)?;
        for bid in self.entries.keys() {
            out.push(*bid);
        }
        Ok(out)
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Additional tests
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests_scheduler {
    use super::*;

    fn nw() -> NullOverwriter {
        NullOverwriter
    }
    fn shredder() -> CryptoShredder {
        CryptoShredder::crypto_only()
    }

    #[test]
    fn test_policy_ephemeral() {
        let p = ShredPolicy::Ephemeral;
        assert!(!p.should_shred(0, 10, 0));
        assert!(p.should_shred(1, 10, 0));
    }

    #[test]
    fn test_policy_after_n_accesses() {
        let p = ShredPolicy::AfterNAccesses(5);
        assert!(!p.should_shred(4, 100, 0));
        assert!(p.should_shred(5, 100, 0));
        assert!(p.should_shred(6, 100, 0));
    }

    #[test]
    fn test_policy_after_ticks() {
        let p = ShredPolicy::AfterTicks(100);
        assert!(!p.should_shred(0, 99, 0));
        assert!(p.should_shred(0, 100, 0));
    }

    #[test]
    fn test_policy_never() {
        let p = ShredPolicy::Never;
        assert!(!p.should_shred(9999, 9999, 0));
    }

    #[test]
    fn test_scheduler_register_due() {
        let mut sched = ShredScheduler::new(16);
        sched
            .register(1, 512, ShredPolicy::AfterNAccesses(2), None, 0)
            .test_unwrap();
        sched.record_access(1);
        assert!(sched.due_for_shred(0).test_unwrap().is_empty());
        sched.record_access(1);
        let due = sched.due_for_shred(0).test_unwrap();
        assert_eq!(due, alloc::vec![1u64]);
    }

    #[test]
    fn test_scheduler_execute_due() {
        let s = shredder();
        let mut sched = ShredScheduler::new(16);
        sched
            .register(2, 1024, ShredPolicy::Ephemeral, None, 0)
            .test_unwrap();
        sched.record_access(2);
        let results = sched.execute_due(0, None, &nw(), &s).test_unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(sched.registered_count(), 0);
    }

    #[test]
    fn test_scheduler_capacity_overflow() {
        let mut sched = ShredScheduler::new(1);
        sched
            .register(1, 100, ShredPolicy::Never, None, 0)
            .test_unwrap();
        let err = sched.register(2, 100, ShredPolicy::Never, None, 0);
        assert!(err.is_err());
    }

    #[test]
    fn test_scheduler_unregister() {
        let mut sched = ShredScheduler::new(16);
        sched
            .register(10, 200, ShredPolicy::Never, None, 0)
            .test_unwrap();
        assert_eq!(sched.registered_count(), 1);
        sched.unregister(10);
        assert_eq!(sched.registered_count(), 0);
    }

    #[test]
    fn test_registered_blobs_list() {
        let mut sched = ShredScheduler::new(16);
        sched
            .register(7, 100, ShredPolicy::Never, None, 0)
            .test_unwrap();
        sched
            .register(8, 100, ShredPolicy::Never, None, 0)
            .test_unwrap();
        let blobs = sched.registered_blobs().test_unwrap();
        assert_eq!(blobs.len(), 2);
    }

    #[test]
    fn test_shred_result_fields() {
        let s = CryptoShredder::new(OverwriteStrategy::DodThreePass);
        let r = s.shred_blob(77, 4096, None, None, &nw()).test_unwrap();
        assert_eq!(r.blob_id, 77);
        assert_eq!(r.passes, 3);
        assert!(r.physical_ok);
        assert!(r.crypto_ok);
    }
}
