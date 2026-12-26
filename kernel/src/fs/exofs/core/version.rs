// kernel/src/fs/exofs/core/version.rs
//
// ═══════════════════════════════════════════════════════════════════════════════
// Version — FormatVersion, feature flags, negotiation, compatibility matrix
// Ring 0 · no_std · Exo-OS
// ═══════════════════════════════════════════════════════════════════════════════
//
// Compatibility rules:
//   VER-01: Same major -> always mountable (rw if minor <=, else ro).
//   VER-02: Different major -> mount refused.
//   VER-03: Feature flags allow graceful degradation.
//   VER-04: The kernel stores FORMAT_VERSION_MAJOR.FORMAT_VERSION_MINOR
//           in the superblock on format.

// ─────────────────────────────────────────────────────────────────────────────
// FormatVersion — on-disk format version
// ─────────────────────────────────────────────────────────────────────────────

/// ExoFS on-disk format version descriptor.
///
/// Stored in the SuperBlock (u16 major + u16 minor = 4 bytes on-disk).
/// The compatibility rule (VER-01/VER-02) is implemented in
/// `check_mount_compatibility`.
#[repr(C)]
#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct FormatVersion {
    pub major: u16,
    pub minor: u16,
}

const _: () = assert!(core::mem::size_of::<FormatVersion>() == 4);

impl core::fmt::Display for FormatVersion {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{}.{}", self.major, self.minor)
    }
}
