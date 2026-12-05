//! ExoFS Key Rotation — rotation policy and execution.
//!
//! Enables renewing keys stored in `KeyStorage` according to time-based
//! or usage-based criteria, with logging of performed rotations.
//!
//! OOM-02 / ARITH-02 / RECUR-01 compliant.

use super::entropy::ENTROPY_POOL;
use super::key_storage::{KeyKind, KeySlotId, KeyStorage};
use crate::fs::exofs::core::{ExofsError, ExofsResult};
use alloc::collections::BTreeMap;
use alloc::vec::Vec;

// ─────────────────────────────────────────────────────────────────────────────
// Types
// ─────────────────────────────────────────────────────────────────────────────

/// Reason for triggering the rotation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RotationReason {
    /// Scheduled (periodic policy).
    Scheduled,
    /// Usage count exceeded.
    UsageLimitReached,
    /// Suspected compromise.
    SecurityAlert,
    /// Manual request.
    Manual,
    /// Initial rotation upon creation.
    Initial,
}

impl core::fmt::Display for RotationReason {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Scheduled => write!(f, "Scheduled"),
            Self::UsageLimitReached => write!(f, "UsageLimitReached"),
            Self::SecurityAlert => write!(f, "SecurityAlert"),
            Self::Manual => write!(f, "Manual"),
            Self::Initial => write!(f, "Initial"),
        }
    }
}

/// Rotation tracking entry for a slot.
#[derive(Debug, Clone)]
pub struct RotationEntry {
    pub slot_id: KeySlotId,
    pub rotation_count: u64,
    pub last_reason: RotationReason,
    pub last_ts: u64,
    pub new_slot_id: Option<KeySlotId>,
}

/// Result of a slot rotation.
#[derive(Debug, Clone)]
pub struct RotationResult {
    pub old_slot: KeySlotId,
    pub new_slot: KeySlotId,
    pub kind: KeyKind,
    pub reason: RotationReason,
}

/// Rotation policy of a slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RotationSchedule {
    /// Manual rotation only.
    OnDemand,
    /// After N uses.
    AfterNUses(u64),
    /// After N rotations of other slots (co-rotation).
    CoRotation,
}

// ─────────────────────────────────────────────────────────────────────────────
// KeyRotation
// ─────────────────────────────────────────────────────────────────────────────

/// Key rotation manager.
pub struct KeyRotation {
    /// Tracking entries per slot.
    entries: BTreeMap<KeySlotId, RotationEntry>,
    /// Policies per slot.
    policies: BTreeMap<KeySlotId, RotationSchedule>,
    /// Compact history (ring buffer).
    history: Vec<RotationResult>,
    /// Maximum history size.
    hist_cap: usize,
}

impl KeyRotation {
    /// Creates a rotation manager.
    pub fn new(hist_cap: usize) -> Self {
        Self {
            entries: BTreeMap::new(),
            policies: BTreeMap::new(),
            history: Vec::new(),
            hist_cap: hist_cap.max(16),
        }
    }

    /// Registers a slot for rotation with a given policy.
    pub fn register(&mut self, slot: KeySlotId, schedule: RotationSchedule) -> ExofsResult<()> {
        self.entries.insert(
            slot,
            RotationEntry {
                slot_id: slot,
                rotation_count: 0,
                last_reason: RotationReason::Initial,
                last_ts: ENTROPY_POOL.random_u64(),
                new_slot_id: None,
            },
        );
        self.policies.insert(slot, schedule);
        Ok(())
    }

    /// Unregisters a slot.
    pub fn unregister(&mut self, slot: KeySlotId) {
        self.entries.remove(&slot);
        self.policies.remove(&slot);
    }

    /// Performs the rotation of a single slot.
    ///
    /// Generates new key material, stores it in a new slot,
    /// revokes the old slot.
    ///
    /// OOM-02.
    pub fn rotate_one(
        &mut self,
        old_slot: KeySlotId,
        kind: KeyKind,
        reason: RotationReason,
        storage: &KeyStorage,
    ) -> ExofsResult<RotationResult> {
        // Generate new key material.
        let raw_vec = ENTROPY_POOL.random_bytes(32)?;
        let mut new_key = [0u8; 32];
        new_key.copy_from_slice(&raw_vec);

        // Store the new slot.
        let new_slot = storage.store_key_256(&new_key, kind)?;

        // Zeroize temporary new key material.
        new_key.iter_mut().for_each(|b| *b = 0);

        // Revoke the old slot.
        let _ = storage.revoke_key(old_slot);

        // Update tracking entry.
        if let Some(entry) = self.entries.get_mut(&old_slot) {
            entry.rotation_count = entry.rotation_count.saturating_add(1);
            entry.last_reason = reason;
            entry.last_ts = ENTROPY_POOL.random_u64();
            entry.new_slot_id = Some(new_slot);
        }

        // Re-register the slot.
        let schedule = self
            .policies
            .get(&old_slot)
            .copied()
            .unwrap_or(RotationSchedule::OnDemand);
        self.register(new_slot, schedule)?;

        let result = RotationResult {
            old_slot,
            new_slot,
            kind,
            reason,
        };

        // History.
        if self.history.len() >= self.hist_cap {
            self.history.remove(0);
        }
        self.history
            .try_reserve(1)
            .map_err(|_| ExofsError::NoMemory)?;
        self.history.push(result.clone());

        Ok(result)
    }

    /// Batch rotation of a set of slots.
    ///
    /// OOM-02.
    pub fn rotate_batch(
        &mut self,
        batch: &[(KeySlotId, KeyKind)],
        reason: RotationReason,
        storage: &KeyStorage,
    ) -> ExofsResult<Vec<RotationResult>> {
        let mut results: Vec<RotationResult> = Vec::new();
        results
            .try_reserve(batch.len())
            .map_err(|_| ExofsError::NoMemory)?;
        for &(slot, kind) in batch {
            match self.rotate_one(slot, kind, reason, storage) {
                Ok(r) => results.push(r),
                Err(e) => return Err(e),
            }
        }
        Ok(results)
    }

    /// Identifies slots that require rotation according to their usage policy.
    ///
    /// OOM-02.
    pub fn due_for_rotation(&self, storage: &KeyStorage) -> ExofsResult<Vec<KeySlotId>> {
        let mut due: Vec<KeySlotId> = Vec::new();
        for (&slot, policy) in &self.policies {
            if let RotationSchedule::AfterNUses(n) = *policy {
                if let Ok(count) = storage.access_count(slot) {
                    if count >= n {
                        due.try_reserve(1).map_err(|_| ExofsError::NoMemory)?;
                        due.push(slot);
                    }
                }
            }
        }
        Ok(due)
    }

    /// Returns the history of the last N rotations.
    ///
    /// OOM-02.
    pub fn recent_history(&self, n: usize) -> ExofsResult<Vec<RotationResult>> {
        let start = self.history.len().saturating_sub(n);
        let mut out: Vec<RotationResult> = Vec::new();
        out.try_reserve(n.min(self.history.len()))
            .map_err(|_| ExofsError::NoMemory)?;
        out.extend_from_slice(&self.history[start..]);
        Ok(out)
    }

    /// Number of recorded rotations for a slot.
    pub fn rotation_count(&self, slot: KeySlotId) -> u64 {
        self.entries
            .get(&slot)
            .map(|e| e.rotation_count)
            .unwrap_or(0)
    }

    /// Total number of registered slots.
    pub fn registered_count(&self) -> usize {
        self.entries.len()
    }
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

    #[test]
    fn test_rotate_one_ok() {
        let ks = ks();
        let old = ks.store_key_256(&[1u8; 32], KeyKind::Volume).test_unwrap();
        let mut r = KeyRotation::new(8);
        r.register(old, RotationSchedule::OnDemand).test_unwrap();
        let res = r
            .rotate_one(old, KeyKind::Volume, RotationReason::Manual, &ks)
            .test_unwrap();
        assert_ne!(res.old_slot, res.new_slot);
        assert_eq!(res.kind, KeyKind::Volume);
    }

    #[test]
    fn test_old_slot_revoked_after_rotation() {
        let ks = ks();
        let old = ks.store_key_256(&[2u8; 32], KeyKind::Master).test_unwrap();
        let mut r = KeyRotation::new(8);
        r.register(old, RotationSchedule::OnDemand).test_unwrap();
        r.rotate_one(old, KeyKind::Master, RotationReason::Scheduled, &ks)
            .test_unwrap();
        assert!(ks.load_key_256(old).is_err());
    }

    #[test]
    fn test_rotate_batch_count() {
        let ks = ks();
        let s1 = ks.store_key_256(&[1u8; 32], KeyKind::Object).test_unwrap();
        let s2 = ks.store_key_256(&[2u8; 32], KeyKind::Object).test_unwrap();
        let mut r = KeyRotation::new(16);
        r.register(s1, RotationSchedule::OnDemand).test_unwrap();
        r.register(s2, RotationSchedule::OnDemand).test_unwrap();
        let results = r
            .rotate_batch(
                &[(s1, KeyKind::Object), (s2, KeyKind::Object)],
                RotationReason::SecurityAlert,
                &ks,
            )
            .test_unwrap();
        assert_eq!(results.len(), 2);
    }

    #[test]
    fn test_rotation_count_increments() {
        let ks = ks();
        let s = ks.store_key_256(&[0u8; 32], KeyKind::Derived).test_unwrap();
        let mut r = KeyRotation::new(8);
        r.register(s, RotationSchedule::OnDemand).test_unwrap();
        r.rotate_one(s, KeyKind::Derived, RotationReason::Manual, &ks)
            .test_unwrap();
        assert_eq!(r.rotation_count(s), 1);
    }

    #[test]
    fn test_recent_history_limited() {
        let ks = ks();
        let mut r = KeyRotation::new(4);
        for i in 0u8..6 {
            let s = ks.store_key_256(&[i; 32], KeyKind::Session).test_unwrap();
            r.register(s, RotationSchedule::OnDemand).test_unwrap();
            r.rotate_one(s, KeyKind::Session, RotationReason::Scheduled, &ks)
                .test_unwrap();
        }
        let hist = r.recent_history(3).test_unwrap();
        assert_eq!(hist.len(), 3);
    }

    #[test]
    fn test_due_for_rotation_after_uses() {
        let ks = ks();
        let s = ks.store_key_256(&[0u8; 32], KeyKind::Volume).test_unwrap();
        // Simulate 5 accesses.
        for _ in 0..5 {
            ks.load_key_256(s).test_unwrap();
        }
        let mut r = KeyRotation::new(8);
        r.register(s, RotationSchedule::AfterNUses(5)).test_unwrap();
        let due = r.due_for_rotation(&ks).test_unwrap();
        assert!(due.contains(&s));
    }

    #[test]
    fn test_unregister_removes() {
        let ks = ks();
        let s = ks.store_key_256(&[0u8; 32], KeyKind::Master).test_unwrap();
        let mut r = KeyRotation::new(8);
        r.register(s, RotationSchedule::OnDemand).test_unwrap();
        assert_eq!(r.registered_count(), 1);
        r.unregister(s);
        assert_eq!(r.registered_count(), 0);
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Co-rotation policy and alert
// ─────────────────────────────────────────────────────────────────────────────

/// Security alert level triggering a co-rotation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum SecurityLevel {
    Normal,
    Elevated,
    Critical,
}

/// Alert handler triggering forced rotations.
pub struct SecurityRotationTrigger {
    level: SecurityLevel,
    manager: KeyRotation,
}

impl SecurityRotationTrigger {
    pub fn new(hist_cap: usize) -> Self {
        Self {
            level: SecurityLevel::Normal,
            manager: KeyRotation::new(hist_cap),
        }
    }

    /// Elevates the security level.
    pub fn elevate(&mut self, new_level: SecurityLevel) {
        self.level = new_level;
    }

    /// Returns `true` if a forced rotation is required.
    pub fn rotation_required(&self) -> bool {
        self.level >= SecurityLevel::Elevated
    }

    /// Forces rotation of all registered slots according to the alert level.
    ///
    /// OOM-02.
    pub fn force_rotate_all(
        &mut self,
        storage: &KeyStorage,
        kinds: &[(KeySlotId, KeyKind)],
    ) -> ExofsResult<Vec<RotationResult>> {
        if !self.rotation_required() {
            return Ok(Vec::new());
        }
        let reason = if self.level >= SecurityLevel::Critical {
            RotationReason::SecurityAlert
        } else {
            RotationReason::Scheduled
        };
        self.manager.rotate_batch(kinds, reason, storage)
    }

    /// Access to the internal manager.
    pub fn manager_ref(&self) -> &KeyRotation {
        &self.manager
    }
    pub fn manager_mut(&mut self) -> &mut KeyRotation {
        &mut self.manager
    }
}

/// Periodic rotation scheduler (based on an epoch counter).
pub struct EpochRotationScheduler {
    epoch: u64,
    epoch_period: u64,
    last_rotation: u64,
}

impl EpochRotationScheduler {
    pub fn new(period: u64) -> Self {
        Self {
            epoch: 0,
            epoch_period: period.max(1),
            last_rotation: 0,
        }
    }

    /// Advances the epoch by one unit.
    ///
    /// ARITH-02: wrapping_add.
    pub fn tick(&mut self) {
        self.epoch = self.epoch.wrapping_add(1);
    }

    /// Returns `true` if the rotation period has elapsed.
    pub fn is_due(&self) -> bool {
        self.epoch.wrapping_sub(self.last_rotation) >= self.epoch_period
    }

    /// Marks the rotation as performed at the current epoch.
    pub fn mark_done(&mut self) {
        self.last_rotation = self.epoch;
    }

    pub fn current_epoch(&self) -> u64 {
        self.epoch
    }
}

#[cfg(test)]
mod scheduler_tests {
    use super::super::key_storage::KeyStorage;
    use super::*;

    #[test]
    fn test_security_trigger_normal_no_rotation() {
        let ks = KeyStorage::new_const();
        let mut t = SecurityRotationTrigger::new(8);
        let r = t.force_rotate_all(&ks, &[]).test_unwrap();
        assert!(r.is_empty());
    }

    #[test]
    fn test_security_trigger_elevated_rotation() {
        let ks = KeyStorage::new_const();
        let s = ks.store_key_256(&[0u8; 32], KeyKind::Volume).test_unwrap();
        let mut t = SecurityRotationTrigger::new(8);
        t.manager_mut()
            .register(s, RotationSchedule::OnDemand)
            .test_unwrap();
        t.elevate(SecurityLevel::Elevated);
        assert!(t.rotation_required());
        let r = t
            .force_rotate_all(&ks, &[(s, KeyKind::Volume)])
            .test_unwrap();
        assert_eq!(r.len(), 1);
    }

    #[test]
    fn test_epoch_scheduler_due() {
        let mut sched = EpochRotationScheduler::new(10);
        for _ in 0..10 {
            sched.tick();
        }
        assert!(sched.is_due());
        sched.mark_done();
        assert!(!sched.is_due());
    }

    #[test]
    fn test_epoch_tick_wrapping() {
        let mut sched = EpochRotationScheduler::new(1);
        sched.tick();
        assert!(sched.is_due());
    }
}
