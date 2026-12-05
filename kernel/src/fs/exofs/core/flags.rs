// kernel/src/fs/exofs/core/flags.rs
//
// ═══════════════════════════════════════════════════════════════════════════════
// Flags — bitfields ObjectFlags, ExtentFlags, EpochFlags, SnapshotFlags,
//         MigrationFlags, MountFlags
// Ring 0 · no_std · Exo-OS
// ═══════════════════════════════════════════════════════════════════════════════

use crate::fs::exofs::core::error::ExofsError;
use core::fmt;
use core::ops::{BitAnd, BitAndAssign, BitOr, BitOrAssign, Not};

// ─────────────────────────────────────────────────────────────────────────────
// Helper macro for no_std bitflags
// ─────────────────────────────────────────────────────────────────────────────

/// Internal macro to generate common methods on bitfields.
macro_rules! impl_flags_common {
    ($T:ty, $Inner:ty) => {
        impl $T {
            /// True if all bits of `flag` are set.
            #[inline]
            pub fn contains(self, flag: Self) -> bool {
                self.0 & flag.0 == flag.0
            }
            /// True if at least one bit of `flag` is set.
            #[inline]
            pub fn contains_any(self, flag: Self) -> bool {
                self.0 & flag.0 != 0
            }
            /// Sets the bits of `flag`.
            #[inline]
            pub fn set(&mut self, flag: Self) {
                self.0 |= flag.0;
            }
            /// Clears the bits of `flag`.
            #[inline]
            pub fn clear(&mut self, flag: Self) {
                self.0 &= !flag.0;
            }
            /// Toggles the bits of `flag`.
            #[inline]
            pub fn toggle(&mut self, flag: Self) {
                self.0 ^= flag.0;
            }
            /// True if no bit is set.
            #[inline]
            pub fn is_empty(self) -> bool {
                self.0 == 0
            }
            /// Returns the raw bits.
            #[inline]
            pub fn bits(self) -> $Inner {
                self.0
            }
            /// Creates from raw bits (no validation).
            #[inline]
            pub fn from_bits_unchecked(bits: $Inner) -> Self {
                Self(bits)
            }
        }
    };
}

// ─────────────────────────────────────────────────────────────────────────────
// ObjectFlags — attributes of a LogicalObject
// ─────────────────────────────────────────────────────────────────────────────

/// Flags of a LogicalObject (u16, stored on-disk as plain u16).
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash)]
#[repr(transparent)]
pub struct ObjectFlags(pub u16);

impl ObjectFlags {
    /// Object is marked for deferred deletion by GC.
    pub const DELETED: Self = Self(1 << 0);
    /// Object contains inline data (< 512 B) — no external blob.
    pub const INLINE_DATA: Self = Self(1 << 1);
    /// Object is encrypted (Secret).
    pub const ENCRYPTED: Self = Self(1 << 2);
    /// Object is compressed.
    pub const COMPRESSED: Self = Self(1 << 3);
    /// Object is deduplicated (shared P-Blob).
    pub const DEDUPED: Self = Self(1 << 4);
    /// Object is a permanent snapshot (pinned epoch).
    pub const SNAPSHOT: Self = Self(1 << 5);
    /// Object requires synchronization before use.
    pub const NEEDS_SYNC: Self = Self(1 << 6);
    /// CoW write in progress (Class1 -> Class2 object promotion).
    pub const COW_PENDING: Self = Self(1 << 7);
    /// Object is being migrated to a different storage tier.
    pub const MIGRATING: Self = Self(1 << 8);
    /// Object is locked (exclusive access by a transaction).
    pub const LOCKED: Self = Self(1 << 9);
    /// Object is immutable (never modifiable after creation).
    pub const IMMUTABLE: Self = Self(1 << 10);
    /// Object belongs to a bundle (group of related objects).
    pub const BUNDLED: Self = Self(1 << 11);
    /// Metadata is dirty in cache.
    pub const META_DIRTY: Self = Self(1 << 12);
    /// Object has been verified by the online integrity verifier.
    pub const VERIFIED: Self = Self(1 << 13);
    // Bits 14-15: reserved for future use.

    /// Mask of all known bits.
    pub const ALL_KNOWN: Self = Self(0x3FFF);

    /// No flag set.
    pub const NONE: Self = Self(0);

    /// Returns Err if unknown bits are set (rule ONDISK-01).
    pub fn from_bits_validated(bits: u16) -> Result<Self, ExofsError> {
        if bits & !Self::ALL_KNOWN.0 != 0 {
            return Err(ExofsError::InvalidArgument);
        }
        Ok(Self(bits))
    }

    /// True if the object can be read (no unresolved dependency).
    pub fn is_readable(self) -> bool {
        !self.contains(Self::LOCKED) && !self.contains(Self::DELETED)
    }

    /// True if the object can be written.
    pub fn is_writable(self) -> bool {
        !self.contains(Self::LOCKED)
            && !self.contains(Self::DELETED)
            && !self.contains(Self::IMMUTABLE)
            && !self.contains(Self::SNAPSHOT)
    }

    /// True if the flag combination is consistent (e.g., not INLINE_DATA + DEDUPED).
    pub fn is_valid_combination(self) -> bool {
        // INLINE_DATA incompatible with DEDUPED (no external blob)
        if self.contains(Self::INLINE_DATA) && self.contains(Self::DEDUPED) {
            return false;
        }
        // IMMUTABLE incompatible with COW_PENDING
        if self.contains(Self::IMMUTABLE) && self.contains(Self::COW_PENDING) {
            return false;
        }
        // SNAPSHOT incompatible with DELETED
        if self.contains(Self::SNAPSHOT) && self.contains(Self::DELETED) {
            return false;
        }
        true
    }
}

impl_flags_common!(ObjectFlags, u16);

impl BitOr for ObjectFlags {
    type Output = Self;
    fn bitor(self, rhs: Self) -> Self {
        Self(self.0 | rhs.0)
    }
}

impl BitAnd for ObjectFlags {
    type Output = Self;
    fn bitand(self, rhs: Self) -> Self {
        Self(self.0 & rhs.0)
    }
}

impl BitOrAssign for ObjectFlags {
    fn bitor_assign(&mut self, rhs: Self) {
        self.0 |= rhs.0;
    }
}

impl BitAndAssign for ObjectFlags {
    fn bitand_assign(&mut self, rhs: Self) {
        self.0 &= rhs.0;
    }
}

impl Not for ObjectFlags {
    type Output = Self;
    fn not(self) -> Self {
        Self(!self.0 & Self::ALL_KNOWN.0)
    }
}

impl fmt::Display for ObjectFlags {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut first = true;
        macro_rules! show {
            ($flag:expr, $name:expr) => {
                if self.contains($flag) {
                    if !first {
                        write!(f, "|")?;
                    }
                    first = false;
                    write!(f, $name)?;
                }
            };
        }
        show!(Self::DELETED, "DELETED");
        show!(Self::INLINE_DATA, "INLINE");
        show!(Self::ENCRYPTED, "ENC");
        show!(Self::COMPRESSED, "COMP");
        show!(Self::DEDUPED, "DEDUP");
        show!(Self::SNAPSHOT, "SNAP");
        show!(Self::NEEDS_SYNC, "SYNC");
        show!(Self::COW_PENDING, "COW");
        show!(Self::MIGRATING, "MIGR");
        show!(Self::LOCKED, "LOCK");
        show!(Self::IMMUTABLE, "IMMUT");
        show!(Self::BUNDLED, "BUNDL");
        show!(Self::META_DIRTY, "DIRTY");
        show!(Self::VERIFIED, "VERIF");
        if first {
            write!(f, "NONE")?;
        }
        Ok(())
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// ObjectFlags builder
// ─────────────────────────────────────────────────────────────────────────────

/// Fluent builder for `ObjectFlags`.
#[derive(Default)]
pub struct ObjectFlagsBuilder(ObjectFlags);

impl ObjectFlagsBuilder {
    pub fn new() -> Self {
        Self(ObjectFlags::NONE)
    }
    pub fn deleted(mut self) -> Self {
        self.0 |= ObjectFlags::DELETED;
        self
    }
    pub fn inline_data(mut self) -> Self {
        self.0 |= ObjectFlags::INLINE_DATA;
        self
    }
    pub fn encrypted(mut self) -> Self {
        self.0 |= ObjectFlags::ENCRYPTED;
        self
    }
    pub fn compressed(mut self) -> Self {
        self.0 |= ObjectFlags::COMPRESSED;
        self
    }
    pub fn deduped(mut self) -> Self {
        self.0 |= ObjectFlags::DEDUPED;
        self
    }
    pub fn snapshot(mut self) -> Self {
        self.0 |= ObjectFlags::SNAPSHOT;
        self
    }
    pub fn immutable(mut self) -> Self {
        self.0 |= ObjectFlags::IMMUTABLE;
        self
    }
    pub fn verified(mut self) -> Self {
        self.0 |= ObjectFlags::VERIFIED;
        self
    }

    /// Builds and validates. Returns an error if the combination is invalid.
    pub fn build(self) -> Result<ObjectFlags, ExofsError> {
        if !self.0.is_valid_combination() {
            return Err(ExofsError::InvalidArgument);
        }
        Ok(self.0)
    }

    /// Builds without validation (debug only).
    pub fn build_unchecked(self) -> ObjectFlags {
        self.0
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// ExtentFlags — attributes of an Extent
// ─────────────────────────────────────────────────────────────────────────────

/// Flags of an Extent (u8).
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash)]
#[repr(transparent)]
pub struct ExtentFlags(pub u8);

impl ExtentFlags {
    /// Extent is sparse (file hole, logical zeros).
    pub const SPARSE: Self = Self(1 << 0);
    /// Extent is compressed inline.
    pub const COMPRESSED: Self = Self(1 << 1);
    /// Extent belongs to a snapshot (read-only).
    pub const SNAPSHOT_RO: Self = Self(1 << 2);
    /// Extent is an encrypted data block.
    pub const ENCRYPTED: Self = Self(1 << 3);
    /// Extent is shared by CoW (ref_count > 1).
    pub const SHARED_COW: Self = Self(1 << 4);
    /// Extent is 4 KiB-aligned (NVMe optimization).
    pub const ALIGNED_4K: Self = Self(1 << 5);
    // Bits 6-7: reserved.

    pub const ALL_KNOWN: Self = Self(0x3F);

    pub fn from_bits_validated(bits: u8) -> Result<Self, ExofsError> {
        if bits & !Self::ALL_KNOWN.0 != 0 {
            return Err(ExofsError::InvalidArgument);
        }
        Ok(Self(bits))
    }

    /// True if this extent has no physical data (zero range).
    #[inline]
    pub fn is_virtual(self) -> bool {
        self.contains(Self::SPARSE)
    }
}

impl_flags_common!(ExtentFlags, u8);

impl BitOr for ExtentFlags {
    type Output = Self;
    fn bitor(self, rhs: Self) -> Self {
        Self(self.0 | rhs.0)
    }
}

impl BitAnd for ExtentFlags {
    type Output = Self;
    fn bitand(self, rhs: Self) -> Self {
        Self(self.0 & rhs.0)
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// EpochFlags — attributes of an EpochRecord or EpochRoot
// ─────────────────────────────────────────────────────────────────────────────

/// Flags of an Epoch (u16, in on-disk EpochRecord).
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash)]
#[repr(transparent)]
pub struct EpochFlags(pub u16);

impl EpochFlags {
    /// Epoch is a permanent snapshot (never collected by GC).
    pub const SNAPSHOT: Self = Self(1 << 0);
    /// Epoch was committed with all 3 full NVMe barriers.
    pub const COMMITTED: Self = Self(1 << 1);
    /// Epoch is in recovery (replayed at boot).
    pub const RECOVERING: Self = Self(1 << 2);
    /// Epoch contains deletion operations.
    pub const HAS_DELETIONS: Self = Self(1 << 3);
    /// Epoch contains relation creations.
    pub const HAS_RELATIONS: Self = Self(1 << 4);
    /// Epoch contains tier migration operations.
    pub const HAS_MIGRATIONS: Self = Self(1 << 5);
    /// Epoch results from a deduplication operation.
    pub const DEDUP_EPOCH: Self = Self(1 << 6);
    /// Epoch is marked to be checked by fsck.
    pub const FSCK_PENDING: Self = Self(1 << 7);
    /// Epoch contains quota updates.
    pub const HAS_QUOTA_OPS: Self = Self(1 << 8);
    /// Epoch has been verified by the online verifier.
    pub const VERIFIED: Self = Self(1 << 9);
    // Bits 10-15: reserved.

    pub const ALL_KNOWN: Self = Self(0x03FF);
    /// Force-committed epoch (e.g., during an emergency).
    pub const FORCE_COMMITTED: Self = Self(1 << 10);

    pub fn from_bits_validated(bits: u16) -> Result<Self, ExofsError> {
        if bits & !Self::ALL_KNOWN.0 != 0 {
            return Err(ExofsError::InvalidArgument);
        }
        Ok(Self(bits))
    }

    /// True if the epoch must never be collected by GC.
    #[inline]
    pub fn is_permanent(self) -> bool {
        self.contains(Self::SNAPSHOT)
    }

    /// True if the epoch is stable (committed and not in recovery).
    #[inline]
    pub fn is_stable(self) -> bool {
        self.contains(Self::COMMITTED) && !self.contains(Self::RECOVERING)
    }

    /// Merges two flag sets (union).
    pub fn merge(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }
}

impl_flags_common!(EpochFlags, u16);

impl BitOr for EpochFlags {
    type Output = Self;
    fn bitor(self, rhs: Self) -> Self {
        Self(self.0 | rhs.0)
    }
}

impl BitAnd for EpochFlags {
    type Output = Self;
    fn bitand(self, rhs: Self) -> Self {
        Self(self.0 & rhs.0)
    }
}

impl BitOrAssign for EpochFlags {
    fn bitor_assign(&mut self, rhs: Self) {
        self.0 |= rhs.0;
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// SnapshotFlags — snapshot-specific attributes
// ─────────────────────────────────────────────────────────────────────────────

/// Flags of an ExoFS Snapshot (u16).
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash)]
#[repr(transparent)]
pub struct SnapshotFlags(pub u16);

impl SnapshotFlags {
    /// Automatic snapshot (created by the GC scheduler).
    pub const AUTO: Self = Self(1 << 0);
    /// User-created snapshot (explicit tag).
    pub const USER: Self = Self(1 << 1);
    /// Verified snapshot (all blobs accessible and consistent).
    pub const VERIFIED: Self = Self(1 << 2);
    /// Snapshot currently being verified.
    pub const VERIFYING: Self = Self(1 << 3);
    /// Snapshot exported to an off-site archive.
    pub const EXPORTED: Self = Self(1 << 4);
    /// Snapshot marked for deferred deletion.
    pub const PENDING_DELETE: Self = Self(1 << 5);
    /// Snapshot based on a parent snapshot (incremental snapshot).
    pub const INCREMENTAL: Self = Self(1 << 6);
    /// Full snapshot (all data, no parent dependency).
    pub const FULL: Self = Self(1 << 7);
    // Bits 8-15: reserved.

    pub const ALL_KNOWN: Self = Self(0x00FF);

    pub fn from_bits_validated(bits: u16) -> Result<Self, ExofsError> {
        if bits & !Self::ALL_KNOWN.0 != 0 {
            return Err(ExofsError::InvalidArgument);
        }
        // FULL and INCREMENTAL are mutually exclusive.
        let s = Self(bits);
        if s.contains(Self::FULL) && s.contains(Self::INCREMENTAL) {
            return Err(ExofsError::InvalidArgument);
        }
        Ok(s)
    }
}

impl_flags_common!(SnapshotFlags, u16);

impl BitOr for SnapshotFlags {
    type Output = Self;
    fn bitor(self, rhs: Self) -> Self {
        Self(self.0 | rhs.0)
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// MigrationFlags — inter-tier migration operations
// ─────────────────────────────────────────────────────────────────────────────

/// Flags of a tier migration operation (u8).
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash)]
#[repr(transparent)]
pub struct MigrationFlags(pub u8);

impl MigrationFlags {
    /// Migration toward hot tier (SSD/NVMe).
    pub const TO_HOT: Self = Self(1 << 0);
    /// Migration toward cold tier (HDD/Archive).
    pub const TO_COLD: Self = Self(1 << 1);
    /// Manually triggered migration.
    pub const MANUAL: Self = Self(1 << 2);
    /// Migration scheduled by the tier scheduler.
    pub const SCHEDULED: Self = Self(1 << 3);
    /// Migration in progress.
    pub const IN_PROGRESS: Self = Self(1 << 4);
    /// Migration completed successfully.
    pub const COMPLETED: Self = Self(1 << 5);
    /// Migration aborted (insufficient target space).
    pub const ABORTED: Self = Self(1 << 6);

    pub const ALL_KNOWN: Self = Self(0x7F);

    pub fn is_in_progress(self) -> bool {
        self.contains(Self::IN_PROGRESS)
    }
    pub fn is_done(self) -> bool {
        self.contains(Self::COMPLETED) | self.contains(Self::ABORTED)
    }
}

impl_flags_common!(MigrationFlags, u8);

// ─────────────────────────────────────────────────────────────────────────────
// MountFlags — runtime mount options
// ─────────────────────────────────────────────────────────────────────────────

/// ExoFS mount flags (u32).
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash)]
#[repr(transparent)]
pub struct MountFlags(pub u32);

impl MountFlags {
    /// Read-only mount.
    pub const READ_ONLY: Self = Self(1 << 0);
    /// Disables the writeback journal.
    pub const NO_JOURNAL: Self = Self(1 << 1);
    /// Degraded mode — mount despite minor corruption.
    pub const DEGRADED: Self = Self(1 << 2);
    /// Disables deduplication at mount time.
    pub const NO_DEDUP: Self = Self(1 << 3);
    /// Disables compression at mount time.
    pub const NO_COMPRESS: Self = Self(1 << 4);
    /// Verifies all checksums on read (paranoid mode).
    pub const VERIFY_ALL: Self = Self(1 << 5);
    /// Enables debug mode (verbose logs).
    pub const DEBUG: Self = Self(1 << 6);
    /// Disables automatic GC.
    pub const NO_GC: Self = Self(1 << 7);
    /// Mount from a snapshot (forced read-only).
    pub const SNAPSHOT_MOUNT: Self = Self(1 << 8);
    /// Disables the path cache (for tests).
    pub const NO_PATH_CACHE: Self = Self(1 << 9);

    pub const ALL_KNOWN: Self = Self(0x03FF);

    pub fn from_bits_validated(bits: u32) -> Result<Self, ExofsError> {
        if bits & !Self::ALL_KNOWN.0 != 0 {
            return Err(ExofsError::InvalidArgument);
        }
        Ok(Self(bits))
    }

    /// True if the filesystem can be mounted writable.
    #[inline]
    pub fn is_writable(self) -> bool {
        !self.contains(Self::READ_ONLY) && !self.contains(Self::SNAPSHOT_MOUNT)
    }

    /// "Performance" profile: disables non-critical checks.
    pub const PERFORMANCE: Self = Self(Self::NO_JOURNAL.0 | Self::NO_GC.0 | Self::NO_PATH_CACHE.0);

    /// "Safety" profile: enables all checks.
    pub const SAFETY: Self = Self(Self::VERIFY_ALL.0);
}

impl_flags_common!(MountFlags, u32);

impl BitOr for MountFlags {
    type Output = Self;
    fn bitor(self, rhs: Self) -> Self {
        Self(self.0 | rhs.0)
    }
}

impl BitOrAssign for MountFlags {
    fn bitor_assign(&mut self, rhs: Self) {
        self.0 |= rhs.0;
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Combined flags validation utilities
// ─────────────────────────────────────────────────────────────────────────────

/// Checks that the ObjectFlags + EpochFlags combination is consistent.
///
/// Rule: IMMUTABLE + COW_PENDING are mutually exclusive.
/// Rule: VERIFIED + FSCK_PENDING are mutually exclusive.
pub fn validate_object_epoch_flags(obj_flags: ObjectFlags, epoch_flags: EpochFlags) -> bool {
    // An immutable object cannot have a pending CoW.
    if obj_flags.0 & ObjectFlags::IMMUTABLE.0 != 0 && obj_flags.0 & ObjectFlags::COW_PENDING.0 != 0
    {
        return false;
    }
    // VERIFIED and FSCK_PENDING are mutually exclusive.
    let verified = EpochFlags::VERIFIED.0;
    let fsck_pend = EpochFlags::FSCK_PENDING.0;
    if epoch_flags.0 & (verified | fsck_pend) == (verified | fsck_pend) {
        return false;
    }
    true
}

/// Creates initial ObjectFlags for a newly created Class1 object.
pub fn initial_class1_flags() -> ObjectFlags {
    ObjectFlags::VERIFIED | ObjectFlags::IMMUTABLE
}

/// Creates initial ObjectFlags for a newly created Class2 object.
pub fn initial_class2_flags() -> ObjectFlags {
    ObjectFlags::NEEDS_SYNC
}

/// Returns true if an object can be included in a snapshot.
pub fn snapshot_eligible(obj: ObjectFlags, snap: SnapshotFlags) -> bool {
    obj.0 & ObjectFlags::DELETED.0 == 0 && snap.0 & SnapshotFlags::PENDING_DELETE.0 == 0
}
