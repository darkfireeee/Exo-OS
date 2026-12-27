// kernel/src/fs/exofs/core/flags.rs
//
// ═══════════════════════════════════════════════════════════════════════════════
// Flags — bitfields ObjectFlags, ExtentFlags, EpochFlags, SnapshotFlags,
//         MigrationFlags, MountFlags
// Ring 0 · no_std · Exo-OS
// ═══════════════════════════════════════════════════════════════════════════════

use core::ops::{BitAnd, BitOr, BitOrAssign};

// ─────────────────────────────────────────────────────────────────────────────
// Helper macro for no_std bitflags
// ─────────────────────────────────────────────────────────────────────────────

/// Internal macro to generate common methods on bitfields.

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
    // Bits 10-15: reserved.

    pub const fn from_bits_unchecked(bits: u16) -> Self {
        Self(bits)
    }

    pub const fn contains(self, flag: Self) -> bool {
        self.0 & flag.0 == flag.0
    }

    pub fn set(&mut self, flag: Self) {
        self.0 |= flag.0;
    }

    /// Merges two flag sets (union).
    pub fn merge(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }
}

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
