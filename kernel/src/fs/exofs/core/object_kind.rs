// kernel/src/fs/exofs/core/object_kind.rs
//
// ═══════════════════════════════════════════════════════════════════════════════
// ObjectKind — semantic type, permission matrix, class constraints
// Ring 0 · no_std · Exo-OS
// ═══════════════════════════════════════════════════════════════════════════════
//
// RULES:
//   KIND-01: PathIndex is ALWAYS Class2, never Class1.
//   KIND-02: Secret -> BlobId NEVER exposed (rule SEC-07).
//   KIND-03: Code -> mandatory ELF validation before exec.
//   KIND-04: Config -> mandatory schema validation before reload.
//   KIND-05: Relation -> always Class1 (immutable once created).
//   ONDISK-01: #[repr(u8)] for deterministic disk layout.

use crate::fs::exofs::core::error::ExofsError;
use crate::fs::exofs::core::object_class::ObjectClass;

// ─────────────────────────────────────────────────────────────────────────────
// ObjectKind
// ─────────────────────────────────────────────────────────────────────────────

/// Semantic type of an ExoFS logical object.
///
/// Stored as 1 byte in the on-disk ObjectHeader.
/// Determines validation rules, permissions, and BlobId visibility.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum ObjectKind {
    /// Generic data (binary or text file).
    Blob = 0,
    /// Executable code — mandatory ELF validation before exec (rule KIND-03).
    Code = 1,
    /// Structured configuration — mandatory schema validation (rule KIND-04).
    Config = 2,
    /// Encrypted secret — BlobId NEVER exposed (rule KIND-02 / SEC-07).
    Secret = 3,
    /// Directory (PathIndex) — always Class2, atomic CoW mutation.
    PathIndex = 4,
    /// Typed link between two objects — always Class1 (rule KIND-05).
    Relation = 5,
}

impl ObjectKind {
    // ────────────────────────────────────────────────────────────────────────────
    // Classification
    // ────────────────────────────────────────────────────────────────────────────

    /// Constructs from on-disk byte. None if unknown variant.
    #[inline]
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::Blob),
            1 => Some(Self::Code),
            2 => Some(Self::Config),
            3 => Some(Self::Secret),
            4 => Some(Self::PathIndex),
            5 => Some(Self::Relation),
            _ => None,
        }
    }

    /// On-disk serialization.
    #[inline]
    pub fn as_u8(self) -> u8 {
        self as u8
    }

    /// Returns true if this object is a directory (PathIndex).
    #[inline]
    pub fn is_directory(self) -> bool {
        matches!(self, Self::PathIndex)
    }

    /// Returns true if the BlobId must NEVER be exposed (rule SEC-07).
    #[inline]
    pub fn is_secret(self) -> bool {
        matches!(self, Self::Secret)
    }

    /// Returns true if the object requires validation before execution.
    #[inline]
    pub fn requires_exec_validation(self) -> bool {
        matches!(self, Self::Code)
    }

    /// Returns true if the object requires schema validation before reload.
    #[inline]
    pub fn requires_schema_validation(self) -> bool {
        matches!(self, Self::Config)
    }

    /// Returns true if the object is a relation (immutable).
    #[inline]
    pub fn is_relation(self) -> bool {
        matches!(self, Self::Relation)
    }

    /// Returns true if this kind accepts inline data.
    ///
    /// PathIndex and Relation have no user inline data.
    #[inline]
    pub fn supports_inline_data(self) -> bool {
        matches!(self, Self::Blob | Self::Config | Self::Code | Self::Secret)
    }

    // ────────────────────────────────────────────────────────────────────────────
    // Default class
    // ────────────────────────────────────────────────────────────────────────────

    /// Default class for this kind.
    ///
    /// PathIndex -> Class2 (rule KIND-01).
    /// Relation  -> Class1 (rule KIND-05).
    /// Secret    -> Class1 (rule CLASS-04).
    /// Others    -> Class1 (content-addressed by default).
    #[inline]
    pub fn default_class(self) -> ObjectClass {
        match self {
            Self::PathIndex => ObjectClass::Class2,
            _ => ObjectClass::Class1,
        }
    }

    /// True if the proposed class is valid for this kind.
    pub fn class_allowed(self, class: ObjectClass) -> bool {
        match self {
            Self::PathIndex => class == ObjectClass::Class2,
            _ => true, // All other kinds accept both classes.
        }
    }

    // ────────────────────────────────────────────────────────────────────────────
    // Permission matrix per operation
    // ────────────────────────────────────────────────────────────────────────────

    /// Checks whether this operation is semantically valid for this kind.
    ///
    /// Examples:
    /// - Exec on a non-Code -> WrongObjectKind
    /// - List on a non-PathIndex -> WrongObjectKind
    pub fn check_kind_operation(self, op: KindOperation) -> Result<(), ExofsError> {
        let ok = match (self, op) {
            // Exec only on Code.
            (Self::Code, KindOperation::Exec) => true,
            (_, KindOperation::Exec) => false,
            // List only on PathIndex.
            (Self::PathIndex, KindOperation::List) => true,
            (_, KindOperation::List) => false,
            // AddChild / RemoveChild only on PathIndex.
            (Self::PathIndex, KindOperation::AddChild) => true,
            (Self::PathIndex, KindOperation::RemoveChild) => true,
            (_, KindOperation::AddChild) => false,
            (_, KindOperation::RemoveChild) => false,
            // Snapshot compatible with all kinds except Relation.
            (Self::Relation, KindOperation::Snapshot) => false,
            (_, KindOperation::Snapshot) => true,
            // Generic read/write allowed on all kinds.
            _ => true,
        };
        if ok {
            Ok(())
        } else {
            Err(ExofsError::WrongObjectKind)
        }
    }

    // ────────────────────────────────────────────────────────────────────────────
    // Storage properties
    // ────────────────────────────────────────────────────────────────────────────

    /// True if deduplication is applicable by default for this kind.
    ///
    /// Secrets are never deduplicated (the encrypted blob includes a nonce).
    #[inline]
    pub fn dedup_applicable(self) -> bool {
        !matches!(self, Self::Secret | Self::Relation)
    }

    /// True if compression is applicable for this kind.
    ///
    /// Code and Config generally benefit from compression.
    /// Secrets: already encrypted (AES-GCM) -> high entropy, no gain.
    #[inline]
    pub fn compression_applicable(self) -> bool {
        !matches!(self, Self::Secret)
    }

    /// True if this kind should be included in permanent snapshots.
    #[inline]
    pub fn included_in_snapshot(self) -> bool {
        true // All kinds are snapshotable.
    }

    /// Logical path prefix used in diagnostic logs.
    pub fn log_prefix(self) -> &'static str {
        match self {
            Self::Blob => "blob",
            Self::Code => "code",
            Self::Config => "config",
            Self::Secret => "secret",
            Self::PathIndex => "dir",
            Self::Relation => "rel",
        }
    }
}

impl core::fmt::Display for ObjectKind {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Blob => write!(f, "Blob"),
            Self::Code => write!(f, "Code"),
            Self::Config => write!(f, "Config"),
            Self::Secret => write!(f, "Secret"),
            Self::PathIndex => write!(f, "PathIndex"),
            Self::Relation => write!(f, "Relation"),
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// KindOperation — operations whose validity depends on kind
// ─────────────────────────────────────────────────────────────────────────────

/// Operations whose semantic validity depends on the object kind.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum KindOperation {
    /// Execution (exec syscall, Code only).
    Exec,
    /// Directory entry listing (PathIndex only).
    List,
    /// Adding a child entry (PathIndex only).
    AddChild,
    /// Removing a child entry (PathIndex only).
    RemoveChild,
    /// Creating an object snapshot.
    Snapshot,
    /// Reading raw content.
    Read,
    /// Writing content.
    Write,
    /// Deleting the object.
    Delete,
    /// Reading metadata.
    Stat,
}

// ─────────────────────────────────────────────────────────────────────────────
// On-disk validation utilities
// ─────────────────────────────────────────────────────────────────────────────

/// Checks that an on-disk byte corresponds to a valid ObjectKind.
///
/// Called when parsing ObjectHeader to detect corruption.
#[inline]
pub fn validate_kind_byte(v: u8) -> Result<ObjectKind, ExofsError> {
    ObjectKind::from_u8(v).ok_or(ExofsError::CorruptedStructure)
}

/// Checks kind + class consistency during on-disk deserialization.
///
/// Returns ExofsError::CorruptedStructure if invalid combination.
pub fn validate_kind_class(kind: ObjectKind, class: ObjectClass) -> Result<(), ExofsError> {
    if !kind.class_allowed(class) {
        return Err(ExofsError::CorruptedStructure);
    }
    Ok(())
}

// ─────────────────────────────────────────────────────────────────────────────
// KindConstraints — structural limits per kind
// ─────────────────────────────────────────────────────────────────────────────

/// Structural constraints of an ObjectKind.
///
/// This data is static and determined at compile time.
/// Consulted during operation validation and allocation.
#[derive(Copy, Clone, Debug)]
pub struct KindConstraints {
    /// Maximum raw content size (bytes).
    pub max_content_bytes: u64,
    /// Minimum raw content size (bytes). 0 = empty allowed.
    pub min_content_bytes: u64,
    /// Maximum number of extents per object.
    pub max_extents: u32,
    /// Preferred storage tier (0 = hot, 1 = warm, 2 = cold).
    pub preferred_tier: u8,
    /// Minimum retention duration in epochs (0 = no retention).
    pub min_retention_epochs: u32,
    /// Whether the kind can be inline in ObjectHeader.
    pub inline_allowed: bool,
    /// Whether the kind requires structural validation on read.
    pub requires_struct_check: bool,
    /// Estimated CoW overhead (percentage × 10, e.g., 15 = 1.5%).
    pub cow_overhead_pct10: u16,
}

impl KindConstraints {
    /// Returns the constraints for a given kind.
    pub const fn for_kind(kind: ObjectKind) -> &'static KindConstraints {
        match kind {
            ObjectKind::Blob => &KIND_CONSTRAINTS_BLOB,
            ObjectKind::Code => &KIND_CONSTRAINTS_CODE,
            ObjectKind::Config => &KIND_CONSTRAINTS_CONFIG,
            ObjectKind::Secret => &KIND_CONSTRAINTS_SECRET,
            ObjectKind::PathIndex => &KIND_CONSTRAINTS_PATHINDEX,
            ObjectKind::Relation => &KIND_CONSTRAINTS_RELATION,
        }
    }
}

/// Constraints for Blob: arbitrary content, very large size allowed.
static KIND_CONSTRAINTS_BLOB: KindConstraints = KindConstraints {
    max_content_bytes: 256 * 1024 * 1024 * 1024, // 256 GiB
    min_content_bytes: 0,
    max_extents: 65536,
    preferred_tier: 1, // warm
    min_retention_epochs: 0,
    inline_allowed: true,
    requires_struct_check: false,
    cow_overhead_pct10: 15, // 1.5%
};

/// Constraints for Code: ELF or bytecode, bounded size.
static KIND_CONSTRAINTS_CODE: KindConstraints = KindConstraints {
    max_content_bytes: 256 * 1024 * 1024, // 256 MiB
    min_content_bytes: 64,                // minimal ELF header
    max_extents: 4096,
    preferred_tier: 0,       // hot (frequently executed)
    min_retention_epochs: 2, // retained for at least 2 epochs
    inline_allowed: false,
    requires_struct_check: true, // ELF validation
    cow_overhead_pct10: 25,      // 2.5%
};

/// Constraints for Config: small structured files.
static KIND_CONSTRAINTS_CONFIG: KindConstraints = KindConstraints {
    max_content_bytes: 4 * 1024 * 1024, // 4 MiB
    min_content_bytes: 0,
    max_extents: 64,
    preferred_tier: 0, // hot
    min_retention_epochs: 1,
    inline_allowed: true,
    requires_struct_check: true, // schema validation
    cow_overhead_pct10: 10,
};

/// Constraints for Secret: encrypted, bounded size, maximum isolation.
static KIND_CONSTRAINTS_SECRET: KindConstraints = KindConstraints {
    max_content_bytes: 64 * 1024, // 64 KiB
    min_content_bytes: 1,
    max_extents: 4,
    preferred_tier: 2,       // cold (slow rotation)
    min_retention_epochs: 4, // retained long-term
    inline_allowed: false,   // never inline (SEC-03)
    requires_struct_check: false,
    cow_overhead_pct10: 50, // 5% (cryptographic padding)
};

/// Constraints for PathIndex: large mutable tree, frequent CoW.
static KIND_CONSTRAINTS_PATHINDEX: KindConstraints = KindConstraints {
    max_content_bytes: 64 * 1024 * 1024, // 64 MiB
    min_content_bytes: 0,
    max_extents: 8192,
    preferred_tier: 0, // hot (frequent access)
    min_retention_epochs: 0,
    inline_allowed: true,
    requires_struct_check: false,
    cow_overhead_pct10: 30, // 3% (frequent CoW)
};

/// Constraints for Relation: fixed triplet, very small.
static KIND_CONSTRAINTS_RELATION: KindConstraints = KindConstraints {
    max_content_bytes: 4096, // 4 KiB — a triplet
    min_content_bytes: 64,
    max_extents: 2,
    preferred_tier: 1, // warm
    min_retention_epochs: 1,
    inline_allowed: true,
    requires_struct_check: false,
    cow_overhead_pct10: 5,
};

// ─────────────────────────────────────────────────────────────────────────────
// KindRetentionPolicy — retention policy per kind
// ─────────────────────────────────────────────────────────────────────────────

/// Retention policy of an object after logical deletion.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum KindRetentionPolicy {
    /// Immediate deletion on GC (no post-delete retention).
    Immediate,
    /// One full epoch retention before GC is allowed.
    OneEpoch,
    /// Two epochs retention before GC (volatile + stable).
    TwoEpochs,
    /// Configured retention — check min_retention_epochs.
    Configured,
}

impl ObjectKind {
    /// Returns the retention policy of this kind.
    pub fn retention_policy(self) -> KindRetentionPolicy {
        match self {
            ObjectKind::Blob => KindRetentionPolicy::OneEpoch,
            ObjectKind::Code => KindRetentionPolicy::TwoEpochs,
            ObjectKind::Config => KindRetentionPolicy::TwoEpochs,
            ObjectKind::Secret => KindRetentionPolicy::TwoEpochs,
            ObjectKind::PathIndex => KindRetentionPolicy::OneEpoch,
            ObjectKind::Relation => KindRetentionPolicy::OneEpoch,
        }
    }

    /// Returns the maximum allowed raw content size for this kind.
    pub fn max_content_bytes(self) -> u64 {
        KindConstraints::for_kind(self).max_content_bytes
    }

    /// Returns the preferred storage tier.
    ///
    /// 0 = hot (NVMe SSD), 1 = warm (SATA SSD), 2 = cold (HDD).
    pub fn preferred_storage_tier(self) -> u8 {
        KindConstraints::for_kind(self).preferred_tier
    }

    /// True if this kind requires an additional structure check.
    ///
    /// Code -> ELF magic check.
    /// Config -> configuration schema check.
    pub fn requires_struct_check(self) -> bool {
        KindConstraints::for_kind(self).requires_struct_check
    }

    /// Estimated CoW overhead in percent × 10 (e.g., 15 = 1.5%).
    ///
    /// Used by the capacity estimator during epoch commits.
    pub fn cow_overhead_pct10(self) -> u16 {
        KindConstraints::for_kind(self).cow_overhead_pct10
    }

    /// True if an upgrade to a target kind is compatible.
    ///
    /// Allowed transitions:
    ///   - Blob    -> Config (if content is validated as schema).
    ///   - Config  -> Blob   (downgrade to arbitrary binary).
    ///   - Others  -> immutable (kind never changes).
    pub fn can_upgrade_to(self, target: Self) -> bool {
        matches!(
            (self, target),
            (ObjectKind::Blob, ObjectKind::Config) | (ObjectKind::Config, ObjectKind::Blob)
        )
    }

    /// POSIX st_mode type mapping (bits 0170000).
    ///
    /// Used during POSIX export of an ExoFS filesystem.
    pub fn posix_type_bits(self) -> u32 {
        match self {
            ObjectKind::Blob => 0o100000,      // regular file
            ObjectKind::Code => 0o100000,      // regular file (executable)
            ObjectKind::Config => 0o100000,    // regular file
            ObjectKind::Secret => 0o100000,    // regular file
            ObjectKind::PathIndex => 0o040000, // directory
            ObjectKind::Relation => 0o120000,  // symlink (close semantics)
        }
    }

    /// Textual description of the kind (for user interface).
    pub fn description(self) -> &'static str {
        match self {
            ObjectKind::Blob => "Binary large object",
            ObjectKind::Code => "Executable code (ELF/bytecode)",
            ObjectKind::Config => "Structured configuration data",
            ObjectKind::Secret => "Encrypted secret material",
            ObjectKind::PathIndex => "Path index (directory)",
            ObjectKind::Relation => "Typed relation (edge)",
        }
    }

    /// MIME prefix for this kind (approximate, for export).
    pub fn mime_type_hint(self) -> &'static str {
        match self {
            ObjectKind::Blob => "application/octet-stream",
            ObjectKind::Code => "application/x-elf",
            ObjectKind::Config => "application/json",
            ObjectKind::Secret => "application/octet-stream",
            ObjectKind::PathIndex => "inode/directory",
            ObjectKind::Relation => "application/x-exofs-relation",
        }
    }

    /// True if this kind is compatible with export to POSIX VFS.
    pub fn posix_exportable(self) -> bool {
        !matches!(self, ObjectKind::Secret | ObjectKind::Relation)
    }

    /// True if inline data (InlineData) can be stored directly
    /// in ObjectHeader for this kind (read optimization).
    pub fn allows_inline_data(self) -> bool {
        KindConstraints::for_kind(self).inline_allowed
    }

    /// True if this kind can have incoming relations.
    pub fn accepts_incoming_relations(self) -> bool {
        !matches!(self, ObjectKind::Relation)
    }

    /// Checks that content size respects the kind's bounds.
    pub fn validate_content_size(self, size_bytes: u64) -> Result<(), ExofsError> {
        let c = KindConstraints::for_kind(self);
        if size_bytes < c.min_content_bytes {
            return Err(ExofsError::InvalidArgument);
        }
        if size_bytes > c.max_content_bytes {
            return Err(ExofsError::ObjectTooLarge);
        }
        Ok(())
    }

    /// Checks that an extent count respects the kind's maximum.
    pub fn validate_extent_count(self, count: u32) -> Result<(), ExofsError> {
        if count > KindConstraints::for_kind(self).max_extents {
            return Err(ExofsError::ObjectTooLarge);
        }
        Ok(())
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// KindOperation — additional implementation
// ─────────────────────────────────────────────────────────────────────────────

impl KindOperation {
    /// True if this operation requires EXEC rights.
    pub fn requires_exec_right(self) -> bool {
        matches!(self, Self::Exec)
    }

    /// True if this operation modifies the namespace structure.
    pub fn modifies_namespace(self) -> bool {
        matches!(self, Self::AddChild | Self::RemoveChild)
    }

    /// True if this operation is read-only.
    pub fn is_read_only(self) -> bool {
        matches!(self, Self::Read | Self::Stat | Self::List | Self::Exec)
    }

    /// Textual description of the operation.
    pub fn name(self) -> &'static str {
        match self {
            Self::Exec => "exec",
            Self::List => "list",
            Self::AddChild => "add_child",
            Self::RemoveChild => "remove_child",
            Self::Snapshot => "snapshot",
            Self::Read => "read",
            Self::Write => "write",
            Self::Delete => "delete",
            Self::Stat => "stat",
        }
    }

    /// True if the operation creates a dependency between two objects.
    pub fn creates_dependency(self) -> bool {
        matches!(self, Self::AddChild | Self::Snapshot)
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Matrix of minimum required rights per (kind, operation)
// ─────────────────────────────────────────────────────────────────────────────

/// Returns the minimum rights required for an operation on a kind.
///
/// Used by the security verification layer to avoid
/// errors from bundling incorrect rights.
pub fn minimum_rights_for_kind_op(kind: ObjectKind, op: KindOperation) -> u32 {
    use crate::fs::exofs::core::rights::{
        RIGHT_CREATE, RIGHT_DELETE, RIGHT_EXEC, RIGHT_LIST, RIGHT_READ, RIGHT_SNAPSHOT_CREATE,
        RIGHT_STAT, RIGHT_WRITE,
    };
    match (kind, op) {
        (_, KindOperation::Stat) => RIGHT_STAT,
        (_, KindOperation::Read) => RIGHT_READ,
        (_, KindOperation::Write) => RIGHT_WRITE,
        (_, KindOperation::Delete) => RIGHT_DELETE,
        (_, KindOperation::Snapshot) => RIGHT_SNAPSHOT_CREATE,
        (ObjectKind::Code, KindOperation::Exec) => RIGHT_EXEC,
        (ObjectKind::PathIndex, KindOperation::List) => RIGHT_LIST,
        (ObjectKind::PathIndex, KindOperation::AddChild) => RIGHT_WRITE | RIGHT_CREATE,
        (ObjectKind::PathIndex, KindOperation::RemoveChild) => RIGHT_WRITE | RIGHT_DELETE,
        _ => RIGHT_READ,
    }
}

/// Checks that an operation is consistent with the kind and provided rights.
///
/// Centralized entry point combining the kind × op matrix and rights.
pub fn check_kind_op_rights(
    kind: ObjectKind,
    op: KindOperation,
    rights: u32,
) -> Result<(), ExofsError> {
    // 1. Check kind × op (semantics).
    kind.check_kind_operation(op)?;
    // 2. Check minimum rights.
    let required = minimum_rights_for_kind_op(kind, op);
    if rights & required != required {
        return Err(ExofsError::PermissionDenied);
    }
    Ok(())
}
