// kernel/src/fs/exofs/epoch/epoch_snapshot.rs
//
// ═══════════════════════════════════════════════════════════════════════════════
// Epoch-based Snapshots — immutable restore points
// Ring 0 · no_std · Exo-OS
// ═══════════════════════════════════════════════════════════════════════════════
//
// An ExoFS snapshot is an EpochPin on a past epoch paired with a
// metadata descriptor. Reading a snapshot uses the snapshotted epoch's
// EpochRecord to locate the corresponding EpochRoot.
//
// RULE EPOCH-07 : snapshots are read-only — no commit possible onto them.
// RULE DAG-01   : no storage/ import — callbacks injected.
// RULE OOM-02   : try_reserve before push.
// RULE ARITH-02 : checked_add / saturating_* for all arithmetic.
// RULE RECUR-01 : no recursion.
//
// Design:
//   - SnapshotRegistry is a global registry protected by a SpinLock.
//   - Maximum capacity: MAX_SNAPSHOTS = 64.
//   - Each snapshot holds an RAII EpochPin.
//   - Permissions are checked via a u64 bitmask (rights_bits).

use alloc::vec::Vec;
use core::fmt;

use crate::fs::exofs::core::{EpochId, ExofsError, ExofsResult, ObjectId};
use crate::fs::exofs::epoch::epoch_pin::{oldest_pinned_epoch, EpochPin, PinReason};
use crate::fs::exofs::epoch::epoch_stats::EPOCH_STATS;
use crate::scheduler::sync::spinlock::SpinLock;

// =============================================================================
// Snapshot rights (internal bitmask, DAG-01 compliant)
// =============================================================================

/// Right bit: snapshot creation allowed.
pub const RIGHT_SNAPSHOT_CREATE: u64 = 1 << 0;
/// Right bit: snapshot deletion allowed.
pub const RIGHT_SNAPSHOT_DELETE: u64 = 1 << 1;
/// Right bit: snapshot listing allowed.
pub const RIGHT_SNAPSHOT_LIST: u64 = 1 << 2;
/// Right bit: reading from a snapshot allowed.
pub const RIGHT_SNAPSHOT_READ: u64 = 1 << 3;

/// Checks whether the rights bitmask allows snapshot creation.
#[inline]
pub fn has_snapshot_create(rights_bits: u64) -> bool {
    rights_bits & RIGHT_SNAPSHOT_CREATE != 0
}

/// Checks whether the rights bitmask allows snapshot deletion.
#[inline]
pub fn has_snapshot_delete(rights_bits: u64) -> bool {
    rights_bits & RIGHT_SNAPSHOT_DELETE != 0
}

/// Checks whether the rights bitmask allows snapshot listing.
#[inline]
pub fn has_snapshot_list(rights_bits: u64) -> bool {
    rights_bits & RIGHT_SNAPSHOT_LIST != 0
}

// =============================================================================
// Snapshot name
// =============================================================================

/// Snapshot name — wraps [u8; 64] to avoid heap allocation.
#[derive(Copy, Clone)]
pub struct SnapshotName([u8; 64]);

impl SnapshotName {
    /// Creates an empty name (zeros).
    pub const fn empty() -> Self {
        Self([0u8; 64])
    }

    /// Creates a name from a UTF-8/byte slice. Truncates to 64 bytes.
    pub fn from_bytes(src: &[u8]) -> Self {
        let mut buf = [0u8; 64];
        let len = src.len().min(64);
        buf[..len].copy_from_slice(&src[..len]);
        Self(buf)
    }

    /// Returns the name as a byte slice (up to first null or 64).
    pub fn as_bytes(&self) -> &[u8] {
        let end = self.0.iter().position(|&b| b == 0).unwrap_or(64);
        &self.0[..end]
    }

    /// Effective name length (bytes before the first null).
    pub fn len(&self) -> usize {
        self.as_bytes().len()
    }

    /// Returns `true` if the name is empty.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl fmt::Debug for SnapshotName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Prints the valid ASCII part or raw bytes if non-ASCII.
        let bytes = self.as_bytes();
        if core::str::from_utf8(bytes).is_ok() {
            write!(
                f,
                "SnapshotName({:?})",
                core::str::from_utf8(bytes).unwrap_or("?")
            )
        } else {
            write!(f, "SnapshotName({:?})", bytes)
        }
    }
}

impl fmt::Display for SnapshotName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let bytes = self.as_bytes();
        match core::str::from_utf8(bytes) {
            Ok(s) => write!(f, "{}", s),
            Err(_) => write!(f, "<non-utf8 name>"),
        }
    }
}

// =============================================================================
// Snapshot descriptor
// =============================================================================

/// In-memory snapshot metadata.
pub struct SnapshotDescriptor {
    /// Unique SnapshotId (allocated by the registry).
    pub snapshot_id: u64,
    /// Epoch pinned by this snapshot.
    pub epoch_id: EpochId,
    /// Snapshot name (max 64 bytes).
    pub name: SnapshotName,
    /// Creation timestamp (TSC cycles).
    pub created_at: u64,
    /// Expiration timestamp (0 = no expiration).
    pub expires_at: u64,
    /// ObjectId of the snapshotted root object.
    pub root_object_id: ObjectId,
    /// RAII pin — keeps the epoch alive as long as the snapshot exists.
    #[allow(dead_code)]
    pin: EpochPin,
}

impl SnapshotDescriptor {
    /// Returns the epoch_id pinned by this snapshot.
    #[inline]
    pub fn pinned_epoch(&self) -> EpochId {
        self.epoch_id
    }

    /// Returns `true` if the snapshot has expired (expires_at != 0 and tsc_now >= expires_at).
    #[inline]
    pub fn is_expired(&self, tsc_now: u64) -> bool {
        self.expires_at != 0 && tsc_now >= self.expires_at
    }

    /// Returns `true` if this snapshot is permanent (no expiration).
    #[inline]
    pub fn is_permanent(&self) -> bool {
        self.expires_at == 0
    }
}

impl fmt::Debug for SnapshotDescriptor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SnapshotDescriptor")
            .field("snapshot_id", &self.snapshot_id)
            .field("epoch_id", &self.epoch_id.0)
            .field("name", &self.name)
            .field("created_at", &self.created_at)
            .field("expires_at", &self.expires_at)
            .finish()
    }
}

// =============================================================================
// Snapshot registry
// =============================================================================

/// Maximum capacity of the snapshot registry.
pub const MAX_SNAPSHOTS: usize = 64;

/// Internal state of the snapshot registry.
struct SnapshotRegistryInner {
    /// List of active snapshots.
    snapshots: Vec<SnapshotDescriptor>,
    /// ID allocation counter (never reused).
    next_id: u64,
    /// Total number of snapshots created (statistic).
    total_created: u64,
    /// Total number of snapshots deleted (statistic).
    total_deleted: u64,
}

impl SnapshotRegistryInner {
    const fn new_uninit() -> Self {
        Self {
            snapshots: Vec::new(),
            next_id: 1,
            total_created: 0,
            total_deleted: 0,
        }
    }
}

/// Global snapshot registry, protected by SpinLock.
pub struct SnapshotRegistry {
    inner: SpinLock<SnapshotRegistryInner>,
}

impl SnapshotRegistry {
    /// Creates an empty registry.
    pub const fn new() -> Self {
        Self {
            inner: SpinLock::new(SnapshotRegistryInner::new_uninit()),
        }
    }

    /// Creates a snapshot and registers it.
    ///
    /// # Parameters
    /// - `rights_bits`    : requester's rights bitmask.
    /// - `epoch_id`       : epoch to pin.
    /// - `root_object_id` : snapshotted root object.
    /// - `name`           : snapshot name (truncated to 64 bytes).
    /// - `timestamp`      : TSC timestamp provided by caller.
    /// - `expires_at`     : expiration TSC (0 = permanent).
    ///
    /// # Returns
    /// - `Ok(snapshot_id)` : unique ID of the new snapshot.
    /// - `Err(ExofsError::PermissionDenied)` : missing right.
    /// - `Err(ExofsError::QuotaExceeded)` : MAX_SNAPSHOTS reached.
    pub fn create(
        &self,
        rights_bits: u64,
        epoch_id: EpochId,
        root_object_id: ObjectId,
        name: &[u8],
        timestamp: u64,
        expires_at: u64,
    ) -> ExofsResult<u64> {
        if !has_snapshot_create(rights_bits) {
            return Err(ExofsError::PermissionDenied);
        }

        let mut inner = self.inner.lock();

        if inner.snapshots.len() >= MAX_SNAPSHOTS {
            return Err(ExofsError::QuotaExceeded);
        }

        // Allocate an ID.
        let snapshot_id = inner.next_id;
        inner.next_id = inner.next_id.saturating_add(1);

        // Create RAII pin (owner = snapshot_id truncated to 32 bits).
        let pin =
            EpochPin::acquire_with_reason(epoch_id, snapshot_id as u32, PinReason::Snapshot, 0)?;

        // Pre-reserve to avoid OOM panic (OOM-02).
        inner
            .snapshots
            .try_reserve(1)
            .map_err(|_| ExofsError::NoMemory)?;

        inner.snapshots.push(SnapshotDescriptor {
            snapshot_id,
            epoch_id,
            name: SnapshotName::from_bytes(name),
            created_at: timestamp,
            expires_at,
            root_object_id,
            pin,
        });

        inner.total_created = inner.total_created.saturating_add(1);
        EPOCH_STATS.inc_snapshots_created();

        Ok(snapshot_id)
    }

    /// Deletes a snapshot by ID.
    ///
    /// # Parameters
    /// - `rights_bits`  : requester's rights bitmask.
    /// - `snapshot_id`  : ID of the snapshot to delete.
    ///
    /// # Returns
    /// - `Ok(())` : snapshot deleted.
    /// - `Err(ExofsError::PermissionDenied)` : missing right.
    /// - `Err(ExofsError::NotFound)` : snapshot not found.
    pub fn delete(&self, rights_bits: u64, snapshot_id: u64) -> ExofsResult<()> {
        if !has_snapshot_delete(rights_bits) {
            return Err(ExofsError::PermissionDenied);
        }

        let mut inner = self.inner.lock();
        let pos = inner
            .snapshots
            .iter()
            .position(|s| s.snapshot_id == snapshot_id)
            .ok_or(ExofsError::NotFound)?;

        // Dropping SnapshotDescriptor releases the EpochPin (RAII).
        inner.snapshots.swap_remove(pos);
        inner.total_deleted = inner.total_deleted.saturating_add(1);
        EPOCH_STATS.inc_snapshots_deleted();

        Ok(())
    }

    /// Finds a snapshot by ID.
    ///
    /// Executes `f` with a reference to the descriptor if found.
    /// Returns `None` if absent.
    pub fn with_snapshot<R, F>(&self, snapshot_id: u64, f: F) -> Option<R>
    where
        F: FnOnce(&SnapshotDescriptor) -> R,
    {
        let inner = self.inner.lock();
        inner
            .snapshots
            .iter()
            .find(|s| s.snapshot_id == snapshot_id)
            .map(f)
    }

    /// Finds a snapshot by epoch_id.
    ///
    /// Returns the snapshot_id of the first snapshot pinning this epoch.
    pub fn find_by_epoch(&self, epoch_id: EpochId) -> Option<u64> {
        let inner = self.inner.lock();
        inner
            .snapshots
            .iter()
            .find(|s| s.epoch_id.0 == epoch_id.0)
            .map(|s| s.snapshot_id)
    }

    /// Returns the number of currently active snapshots.
    pub fn active_count(&self) -> usize {
        self.inner.lock().snapshots.len()
    }

    /// Returns `true` if the registry is full.
    pub fn is_full(&self) -> bool {
        self.inner.lock().snapshots.len() >= MAX_SNAPSHOTS
    }

    /// Expires and deletes snapshots whose `expires_at <= tsc_now`.
    ///
    /// Returns the number of expired snapshots removed.
    /// RECUR-01: linear iteration, no recursion.
    pub fn expire_snapshots(&self, tsc_now: u64) -> usize {
        let mut inner = self.inner.lock();
        let before = inner.snapshots.len();

        // Collect indices to delete (descending order for stable swap_remove).
        let mut to_remove: Vec<usize> = Vec::new();
        for (i, s) in inner.snapshots.iter().enumerate() {
            if s.is_expired(tsc_now) {
                // try_reserve not required: len <= MAX_SNAPSHOTS = 64.
                let _ = to_remove.try_reserve(1);
                to_remove.push(i);
            }
        }

        // Delete in descending order (swap_remove preserves lower indices).
        for &idx in to_remove.iter().rev() {
            inner.snapshots.swap_remove(idx);
            inner.total_deleted = inner.total_deleted.saturating_add(1);
        }

        let removed = before.saturating_sub(inner.snapshots.len());
        removed
    }

    /// Collects a snapshot of registry statistics.
    pub fn stats(&self) -> SnapshotRegistryStats {
        let inner = self.inner.lock();
        SnapshotRegistryStats {
            active_count: inner.snapshots.len() as u32,
            total_created: inner.total_created,
            total_deleted: inner.total_deleted,
            oldest_epoch: oldest_pinned_epoch(),
        }
    }

    /// Lists all active snapshot_ids into the provided Vec.
    ///
    /// # Parameters
    /// - `out`         : output Vec (pre-allocated by caller).
    /// - `rights_bits` : must have RIGHT_SNAPSHOT_LIST.
    pub fn list_ids(&self, out: &mut Vec<u64>, rights_bits: u64) -> ExofsResult<()> {
        if !has_snapshot_list(rights_bits) {
            return Err(ExofsError::PermissionDenied);
        }
        let inner = self.inner.lock();
        out.try_reserve(inner.snapshots.len())
            .map_err(|_| ExofsError::NoMemory)?;
        for s in &inner.snapshots {
            out.push(s.snapshot_id);
        }
        Ok(())
    }
}

/// Global snapshot registry.
pub static SNAPSHOT_REGISTRY: SnapshotRegistry = SnapshotRegistry::new();

// =============================================================================
// Registry statistics
// =============================================================================

/// Immutable snapshot of snapshot registry statistics.
#[derive(Debug, Copy, Clone)]
pub struct SnapshotRegistryStats {
    /// Number of currently active snapshots.
    pub active_count: u32,
    /// Total snapshots created since startup.
    pub total_created: u64,
    /// Total snapshots deleted (or expired) since startup.
    pub total_deleted: u64,
    /// Oldest epoch pinned by a snapshot (None if none).
    pub oldest_epoch: Option<EpochId>,
}

impl fmt::Display for SnapshotRegistryStats {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "SnapshotRegistry {{ active={}, created={}, deleted={}, oldest_epoch={} }}",
            self.active_count,
            self.total_created,
            self.total_deleted,
            self.oldest_epoch.map_or(0, |e| e.0),
        )
    }
}

// =============================================================================
// Convenience API (free functions)
// =============================================================================

/// Creates a snapshot in the global registry.
///
/// See `SnapshotRegistry::create` for full documentation.
pub fn create_snapshot(
    rights_bits: u64,
    epoch_id: EpochId,
    root_object_id: ObjectId,
    name: &[u8],
    timestamp: u64,
) -> ExofsResult<u64> {
    SNAPSHOT_REGISTRY.create(rights_bits, epoch_id, root_object_id, name, timestamp, 0)
}

/// Creates a snapshot with expiration in the global registry.
pub fn create_snapshot_with_expiry(
    rights_bits: u64,
    epoch_id: EpochId,
    root_object_id: ObjectId,
    name: &[u8],
    timestamp: u64,
    expires_at: u64,
) -> ExofsResult<u64> {
    SNAPSHOT_REGISTRY.create(
        rights_bits,
        epoch_id,
        root_object_id,
        name,
        timestamp,
        expires_at,
    )
}

/// Deletes a snapshot from the global registry.
pub fn delete_snapshot(rights_bits: u64, snapshot_id: u64) -> ExofsResult<()> {
    SNAPSHOT_REGISTRY.delete(rights_bits, snapshot_id)
}

/// Returns the epoch_id pinned by a given snapshot.
///
/// Returns `None` if the snapshot does not exist.
pub fn snapshot_epoch_id(snapshot_id: u64) -> Option<EpochId> {
    SNAPSHOT_REGISTRY.with_snapshot(snapshot_id, |s| s.epoch_id)
}

/// Returns `true` if the given epoch is still referenced by a snapshot.
pub fn epoch_has_snapshot(epoch_id: EpochId) -> bool {
    SNAPSHOT_REGISTRY.find_by_epoch(epoch_id).is_some()
}

/// Collects global registry statistics.
pub fn snapshot_registry_stats() -> SnapshotRegistryStats {
    SNAPSHOT_REGISTRY.stats()
}

/// Expires snapshots whose TSC has exceeded expires_at.
///
/// Returns the number of snapshots deleted.
pub fn expire_snapshots(tsc_now: u64) -> usize {
    SNAPSHOT_REGISTRY.expire_snapshots(tsc_now)
}
