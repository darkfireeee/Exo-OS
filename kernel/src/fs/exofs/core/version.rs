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

use crate::fs::exofs::core::constants::{FORMAT_VERSION_MAJOR, FORMAT_VERSION_MINOR};
use crate::fs::exofs::core::error::ExofsError;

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

impl FormatVersion {
    /// Current ExoFS kernel version.
    pub const CURRENT: Self = Self {
        major: FORMAT_VERSION_MAJOR,
        minor: FORMAT_VERSION_MINOR,
    };

    /// Minimum readable version (backward compatibility guaranteed down to 1.0).
    pub const MIN_READABLE: Self = Self { major: 1, minor: 0 };

    /// Creates a FormatVersion from two integers.
    #[inline]
    pub const fn new(major: u16, minor: u16) -> Self {
        Self { major, minor }
    }

    /// Deserialization from 4 on-disk bytes (little-endian).
    #[inline]
    pub fn from_le_bytes(b: [u8; 4]) -> Self {
        Self {
            major: u16::from_le_bytes([b[0], b[1]]),
            minor: u16::from_le_bytes([b[2], b[3]]),
        }
    }

    /// Serialization to 4 on-disk bytes (little-endian).
    #[inline]
    pub fn to_le_bytes(self) -> [u8; 4] {
        let mj = self.major.to_le_bytes();
        let mn = self.minor.to_le_bytes();
        [mj[0], mj[1], mn[0], mn[1]]
    }

    /// Returns true/Ok if this version can be mounted by the current kernel.
    ///
    /// Rule VER-01: same major -> OK. Rule VER-02: different major -> Err.
    pub fn is_compatible_with_current(self) -> Result<(), ExofsError> {
        if self.major != FORMAT_VERSION_MAJOR {
            return Err(ExofsError::IncompatibleVersion);
        }
        // Higher minor = newer format, read-only mount allowed.
        Ok(())
    }

    /// Mountable read-write (minor <= current, same major).
    #[allow(clippy::absurd_extreme_comparisons)]
    pub fn is_read_write_compatible(self) -> bool {
        self.major == FORMAT_VERSION_MAJOR && self.minor <= FORMAT_VERSION_MINOR
    }

    /// Requires migration before rw mount (future minor, same major).
    pub fn requires_migration(self) -> bool {
        self.major == FORMAT_VERSION_MAJOR && self.minor > FORMAT_VERSION_MINOR
    }

    /// Strictly verifies that the version matches CURRENT.
    pub fn is_exact(self) -> Result<(), ExofsError> {
        if self != Self::CURRENT {
            Err(ExofsError::IncompatibleVersion)
        } else {
            Ok(())
        }
    }
}

impl core::fmt::Display for FormatVersion {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{}.{}", self.major, self.minor)
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// FeatureFlags — optional format features
// ─────────────────────────────────────────────────────────────────────────────

/// Feature flags persisted in the SuperBlock (u32 on-disk).
///
/// Allow graceful degradation if a feature is unknown
/// to the current kernel (rule VER-03).
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
#[repr(transparent)]
pub struct FeatureFlags(pub u32);

impl FeatureFlags {
    /// Bit 0: deduplication enabled (chunk-store present).
    pub const DEDUP: Self = Self(1 << 0);
    /// Bit 1: compression enabled (LZ4 or Zstd format used).
    pub const COMPRESSION: Self = Self(1 << 1);
    /// Bit 2: blob encryption enabled (AES-256-GCM).
    pub const ENCRYPTION: Self = Self(1 << 2);
    /// Bit 3: snapshots enabled (permanent epoch slot present).
    pub const SNAPSHOTS: Self = Self(1 << 3);
    /// Bit 4: typed relations enabled (relation graph stored).
    pub const RELATIONS: Self = Self(1 << 4);
    /// Bit 5: quota namespaces enabled.
    pub const QUOTAS: Self = Self(1 << 5);
    /// Bit 6: NUMA placement hints stored in blobs.
    pub const NUMA_HINTS: Self = Self(1 << 6);
    /// Bit 7: PathIndex v2 (normalized UTF-8 names support).
    pub const PATH_V2: Self = Self(1 << 7);

    /// Mask of all features known to this kernel.
    pub const KNOWN: Self = Self(0x0000_00FF);

    #[inline]
    pub fn has(self, flag: Self) -> bool {
        self.0 & flag.0 == flag.0
    }
    #[inline]
    pub fn set(&mut self, flag: Self) {
        self.0 |= flag.0;
    }
    #[inline]
    pub fn clear(&mut self, flag: Self) {
        self.0 &= !flag.0;
    }

    /// True if this flag set contains features unknown to the current kernel.
    #[inline]
    pub fn has_unknown_features(self) -> bool {
        self.0 & !Self::KNOWN.0 != 0
    }

    /// Returns the mask of unknown features (for logging/diagnostics).
    #[inline]
    pub fn unknown_features(self) -> u32 {
        self.0 & !Self::KNOWN.0
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// VersionNegotiator — mount decision
// ─────────────────────────────────────────────────────────────────────────────

/// Result of mount-time version negotiation.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum MountCompatibility {
    /// Full read-write mount possible.
    ReadWrite,
    /// Read-only mount recommended (unknown future feature).
    ReadOnly,
    /// Mount refused (incompatible major or unknown mandatory features).
    Rejected,
}

/// Negotiates mount compatibility from on-disk version and features.
///
/// Applied rules:
///   1. Different major -> Rejected (VER-02).
///   2. Unknown features -> ReadOnly (graceful degradation, VER-03).
///   3. Future minor without unknown features -> ReadOnly (VER-01).
///   4. Otherwise -> ReadWrite.
pub fn negotiate_mount(
    disk_version: FormatVersion,
    disk_features: FeatureFlags,
) -> MountCompatibility {
    // Rule VER-02: different major = absolute rejection.
    if disk_version.major != FORMAT_VERSION_MAJOR {
        return MountCompatibility::Rejected;
    }
    // Unknown features -> degrade to ro (VER-03).
    if disk_features.has_unknown_features() {
        return MountCompatibility::ReadOnly;
    }
    // Higher minor -> ro as a precaution (VER-01).
    if disk_version.minor > FORMAT_VERSION_MINOR {
        return MountCompatibility::ReadOnly;
    }
    MountCompatibility::ReadWrite
}

// ─────────────────────────────────────────────────────────────────────────────
// VersionNegotiationResult — detailed negotiation result
// ─────────────────────────────────────────────────────────────────────────────

/// Detailed result of compatibility negotiation.
#[derive(Clone, Debug)]
pub struct VersionNegotiationResult {
    /// Final compatibility result.
    pub compat: MountCompatibility,
    /// Version found on disk.
    pub disk_ver: FormatVersion,
    /// Features found on disk.
    pub disk_feat: FeatureFlags,
    /// Human-readable reason for the decision.
    pub reason: &'static str,
    /// Detected unknown features (masked bits).
    pub unknown_features: u32,
}

impl VersionNegotiationResult {
    /// True if mounting is allowed (rw or ro).
    pub fn is_mountable(&self) -> bool {
        !matches!(self.compat, MountCompatibility::Rejected)
    }

    /// True if mounting is read-write.
    pub fn is_read_write(&self) -> bool {
        matches!(self.compat, MountCompatibility::ReadWrite)
    }
}

/// Detailed negotiation with reason.
pub fn negotiate_mount_detailed(
    disk_version: FormatVersion,
    disk_features: FeatureFlags,
) -> VersionNegotiationResult {
    let unknown = disk_features.unknown_features();

    if disk_version.major != FORMAT_VERSION_MAJOR {
        return VersionNegotiationResult {
            compat: MountCompatibility::Rejected,
            disk_ver: disk_version,
            disk_feat: disk_features,
            reason: "incompatible major version (VER-02)",
            unknown_features: unknown,
        };
    }
    if unknown != 0 {
        return VersionNegotiationResult {
            compat: MountCompatibility::ReadOnly,
            disk_ver: disk_version,
            disk_feat: disk_features,
            reason: "unknown feature flags present (VER-03)",
            unknown_features: unknown,
        };
    }
    if disk_version.minor > FORMAT_VERSION_MINOR {
        return VersionNegotiationResult {
            compat: MountCompatibility::ReadOnly,
            disk_ver: disk_version,
            disk_feat: disk_features,
            reason: "future minor version, degraded to read-only (VER-01)",
            unknown_features: 0,
        };
    }
    VersionNegotiationResult {
        compat: MountCompatibility::ReadWrite,
        disk_ver: disk_version,
        disk_feat: disk_features,
        reason: "fully compatible",
        unknown_features: 0,
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// FeatureFlagsBuilder — fluent construction of FeatureFlags
// ─────────────────────────────────────────────────────────────────────────────

/// Fluent builder for FeatureFlags.
#[derive(Default, Clone, Debug)]
pub struct FeatureFlagsBuilder(u32);

impl FeatureFlagsBuilder {
    /// Starts with no flags.
    pub fn new() -> Self {
        Self(0)
    }

    /// Enables deduplication.
    pub fn dedup(mut self) -> Self {
        self.0 |= FeatureFlags::DEDUP.0;
        self
    }
    /// Enables compression.
    pub fn compression(mut self) -> Self {
        self.0 |= FeatureFlags::COMPRESSION.0;
        self
    }
    /// Enables encryption.
    pub fn encryption(mut self) -> Self {
        self.0 |= FeatureFlags::ENCRYPTION.0;
        self
    }
    /// Enables snapshots.
    pub fn snapshots(mut self) -> Self {
        self.0 |= FeatureFlags::SNAPSHOTS.0;
        self
    }
    /// Enables relations.
    pub fn relations(mut self) -> Self {
        self.0 |= FeatureFlags::RELATIONS.0;
        self
    }
    /// Enables quotas.
    pub fn quotas(mut self) -> Self {
        self.0 |= FeatureFlags::QUOTAS.0;
        self
    }
    /// Enables NUMA hints.
    pub fn numa_hints(mut self) -> Self {
        self.0 |= FeatureFlags::NUMA_HINTS.0;
        self
    }
    /// Enables path v2 format.
    pub fn path_v2(mut self) -> Self {
        self.0 |= FeatureFlags::PATH_V2.0;
        self
    }

    /// Builds the final FeatureFlags.
    pub fn build(self) -> FeatureFlags {
        FeatureFlags(self.0)
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Feature dependencies
// ─────────────────────────────────────────────────────────────────────────────

/// Dependency between two FeatureFlags.
#[derive(Copy, Clone, Debug)]
pub struct FeatureDependency {
    /// Dependent feature.
    pub feature: FeatureFlags,
    /// Required feature (prerequisite).
    pub requires: FeatureFlags,
    /// Human-readable description.
    pub desc: &'static str,
}

/// Table of feature dependencies.
///
/// Example: ENCRYPTION requires SNAPSHOTS (for recovery key store).
static FEATURE_DEPS: &[FeatureDependency] = &[
    FeatureDependency {
        feature: FeatureFlags::ENCRYPTION,
        requires: FeatureFlags::SNAPSHOTS,
        desc: "ENCRYPTION requires SNAPSHOTS (key store recovery)",
    },
    FeatureDependency {
        feature: FeatureFlags::PATH_V2,
        requires: FeatureFlags::RELATIONS,
        desc: "PATH_V2 requires RELATIONS (typed edges)",
    },
];

/// Verifies that feature dependencies are satisfied.
///
/// Returns the first unsatisfied dependency, or None if everything is OK.
/// RECUR-01: while only.
pub fn check_feature_dependencies(flags: FeatureFlags) -> Option<&'static FeatureDependency> {
    let mut i = 0usize;
    while i < FEATURE_DEPS.len() {
        let dep = &FEATURE_DEPS[i];
        if flags.has(dep.feature) && !flags.has(dep.requires) {
            return Some(dep);
        }
        i = i.wrapping_add(1);
    }
    None
}

// ─────────────────────────────────────────────────────────────────────────────
// Version history — migration table
// ─────────────────────────────────────────────────────────────────────────────

/// Entry in the ExoFS format version history.
#[derive(Copy, Clone, Debug)]
pub struct VersionHistoryEntry {
    pub version: FormatVersion,
    pub description: &'static str,
    pub added_features: u32,
    pub deprecated_features: u32,
}

/// Static table of ExoFS format versions.
static VERSION_HISTORY: &[VersionHistoryEntry] = &[VersionHistoryEntry {
    version: FormatVersion { major: 1, minor: 0 },
    description: "Initial ExoFS format — blobs, code, config, secret, pathindex, relation",
    added_features: FeatureFlags::DEDUP.0 | FeatureFlags::COMPRESSION.0 | FeatureFlags::SNAPSHOTS.0,
    deprecated_features: 0,
}];

/// Returns the history entry for a given version, or None.
/// RECUR-01: while.
pub fn version_history_entry(v: FormatVersion) -> Option<&'static VersionHistoryEntry> {
    let mut i = 0usize;
    while i < VERSION_HISTORY.len() {
        let e = &VERSION_HISTORY[i];
        if e.version.major == v.major && e.version.minor == v.minor {
            return Some(e);
        }
        i = i.wrapping_add(1);
    }
    None
}

// ─────────────────────────────────────────────────────────────────────────────
// MigrationDescriptor — description of a migration path
// ─────────────────────────────────────────────────────────────────────────────

/// Descriptor of a migration path between two versions.
#[derive(Copy, Clone, Debug)]
pub struct MigrationDescriptor {
    pub from: FormatVersion,
    pub to: FormatVersion,
    /// Estimated cost in epochs.
    pub estimated_epochs: u32,
    /// Migration can be performed online (without unmounting the volume).
    pub online: bool,
    pub description: &'static str,
}

/// Returns the applicable migration descriptor, if available.
///
/// Returns None if no auto migration is available.
pub fn find_migration_path(from: FormatVersion, to: FormatVersion) -> Option<MigrationDescriptor> {
    // For now only a 1.0->1.x migration is defined.
    if from.major == 1 && to.major == 1 && to.minor > from.minor {
        Some(MigrationDescriptor {
            from,
            to,
            estimated_epochs: (to.minor - from.minor) as u32 * 2,
            online: true,
            description: "incremental minor version migration",
        })
    } else {
        None
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Per-feature overhead estimation
// ─────────────────────────────────────────────────────────────────────────────

/// On-disk overhead added by a feature (percentage × 10).
///
/// Example: DEDUP = 5 -> 0.5% metadata overhead.
/// ARITH-02: raw u32 values.
pub fn feature_overhead_pct10(feature: u32) -> u32 {
    if feature == FeatureFlags::DEDUP.0 {
        return 5;
    }
    if feature == FeatureFlags::COMPRESSION.0 {
        return 3;
    }
    if feature == FeatureFlags::ENCRYPTION.0 {
        return 10;
    }
    if feature == FeatureFlags::SNAPSHOTS.0 {
        return 8;
    }
    if feature == FeatureFlags::RELATIONS.0 {
        return 4;
    }
    if feature == FeatureFlags::QUOTAS.0 {
        return 2;
    }
    if feature == FeatureFlags::NUMA_HINTS.0 {
        return 1;
    }
    if feature == FeatureFlags::PATH_V2.0 {
        return 3;
    }
    0
}

/// Total overhead × 10 for a set of enabled features.
/// ARITH-02: saturating_add. RECUR-01: while.
pub fn total_features_overhead_pct10(flags: FeatureFlags) -> u32 {
    let mut total = 0u32;
    let mut bit = 1u32;
    while bit <= FeatureFlags::KNOWN.0 {
        if flags.has(FeatureFlags(bit)) {
            total = total.saturating_add(feature_overhead_pct10(bit));
        }
        bit = bit.wrapping_shl(1);
    }
    total
}

// ─────────────────────────────────────────────────────────────────────────────
// Format validation against disk geometry
// ─────────────────────────────────────────────────────────────────────────────

/// Validates that the version is consistent with the provided on-disk geometries.
///
/// Checked parameters:
///   - version within the known range.
///   - features without missing dependencies.
///   - total overhead < 50% (corruption protection).
pub fn validate_version_on_disk(
    version: FormatVersion,
    features: FeatureFlags,
) -> Result<(), &'static str> {
    // Unknown major version.
    if version.major > FORMAT_VERSION_MAJOR {
        return Err("unknown major version");
    }
    // Feature dependencies.
    if let Some(dep) = check_feature_dependencies(features) {
        return Err(dep.desc);
    }
    // Reasonable total overhead.
    if total_features_overhead_pct10(features) > 500 {
        return Err("feature overhead exceeds 50%, likely corrupted");
    }
    Ok(())
}

// ─────────────────────────────────────────────────────────────────────────────
// Format and final verification utilities
// ─────────────────────────────────────────────────────────────────────────────

/// Serializes a FormatVersion into 4 little-endian bytes (ONDISK-01).
///
/// Format: [minor_lo, minor_hi, major_lo, major_hi]
pub fn version_to_le_bytes(v: FormatVersion) -> [u8; 4] {
    let [m0, m1] = v.minor.to_le_bytes();
    let [maj0, maj1] = v.major.to_le_bytes();
    [m0, m1, maj0, maj1]
}

/// Deserializes a FormatVersion from 4 little-endian bytes.
pub fn version_from_le_bytes(b: [u8; 4]) -> FormatVersion {
    let minor = u16::from_le_bytes([b[0], b[1]]);
    let major = u16::from_le_bytes([b[2], b[3]]);
    FormatVersion { major, minor }
}

/// Returns true if two versions are identical (exact match).
pub fn versions_equal(a: FormatVersion, b: FormatVersion) -> bool {
    a.major == b.major && a.minor == b.minor
}

/// Returns true if version `a` is older than `b`.
pub fn version_less_than(a: FormatVersion, b: FormatVersion) -> bool {
    (a.major, a.minor) < (b.major, b.minor)
}

/// Returns the newer version between two candidates.
pub fn version_max(a: FormatVersion, b: FormatVersion) -> FormatVersion {
    if version_less_than(a, b) {
        b
    } else {
        a
    }
}

/// True if a feature is required for a given operation.
///
/// Some operations are only available if a feature is enabled.
/// For example, a snapshot requires SNAPSHOTS.
pub fn feature_required_for(op: &str, features: FeatureFlags) -> bool {
    match op {
        "snapshot" => features.has(FeatureFlags::SNAPSHOTS),
        "dedup" => features.has(FeatureFlags::DEDUP),
        "compress" => features.has(FeatureFlags::COMPRESSION),
        "encrypt" => features.has(FeatureFlags::ENCRYPTION),
        "quota" => features.has(FeatureFlags::QUOTAS),
        _ => true, // unknown feature -> allowed by default
    }
}
