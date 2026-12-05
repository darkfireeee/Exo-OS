// kernel/src/fs/exofs/core/rights.rs
//
// ═══════════════════════════════════════════════════════════════════════════════
// ExoFS Rights — RightsMask, constants, predefined sets, verification
// Ring 0 · no_std · Exo-OS
// ═══════════════════════════════════════════════════════════════════════════════
//
// ExoFS rights are stored in CapTokens as a u32 bitmask.
// Bits 0-9   : generic VFS rights (defined in security/)
// Bits 10-15 : ExoFS-specific rights (defined here)
// Bits 16-31 : reserved for extensions
//
// RULE SEC-03: every privileged operation must verify the associated Right.
// RULE SEC-07: BlobId of a Secret -> NEVER exposed, even with INSPECT_CONTENT.

// ─────────────────────────────────────────────────────────────────────────────
// Rights constants
// ─────────────────────────────────────────────────────────────────────────────

/// Right to read the content of an object (raw or inline data).
pub const RIGHT_READ: u32 = 1 << 0;
/// Right to write / modify content (Class2 only).
pub const RIGHT_WRITE: u32 = 1 << 1;
/// Right to create new objects in the namespace.
pub const RIGHT_CREATE: u32 = 1 << 2;
/// Right to delete an object (soft-delete).
pub const RIGHT_DELETE: u32 = 1 << 3;
/// Right to read metadata (stat, kind, class, epoch).
pub const RIGHT_STAT: u32 = 1 << 4;
/// Right to modify metadata (rename, chmod equivalent).
pub const RIGHT_SETMETA: u32 = 1 << 5;
/// Right to list the contents of a PathIndex.
pub const RIGHT_LIST: u32 = 1 << 6;
/// Right to execute a Code object (after ELF validation).
pub const RIGHT_EXEC: u32 = 1 << 7;
/// Right to change the owner of an object.
pub const RIGHT_CHOWN: u32 = 1 << 8;
/// Right to change the access rights of an object.
pub const RIGHT_CHMOD: u32 = 1 << 9;
/// Right to inspect the content hash (exposes BlobId, except Secret — rule SEC-07).
pub const RIGHT_INSPECT_CONTENT: u32 = 1 << 10;
/// Right to create a permanent snapshot of the current epoch.
pub const RIGHT_SNAPSHOT_CREATE: u32 = 1 << 11;
/// Right to create a typed relation between objects.
pub const RIGHT_RELATION_CREATE: u32 = 1 << 12;
/// Right to manually trigger GC.
pub const RIGHT_GC_TRIGGER: u32 = 1 << 13;
/// Right to export objects via ExoAR/stream.
pub const RIGHT_EXPORT: u32 = 1 << 14;
/// Right to import blobs from an external archive.
pub const RIGHT_IMPORT: u32 = 1 << 15;
/// Administration right — full privileged access (format, reconfiguration).
pub const RIGHT_ADMIN: u32 = 1 << 16;

/// Mask of all defined ExoFS rights (bits 0-16, **RIGHT_ADMIN included**).
///
/// FIX-SEC-T0.1: previously `0x0000_FFFF` (bits 0-15) excluded `RIGHT_ADMIN`
/// (bit 16). Consequence: `from_bits`/`add`/`validate_external_mask` stripped
/// admin and `verify_cap` masked it out before testing -> `RIGHT_ADMIN` was
/// **unconstructible and unverifiable** (every operation requiring admin returned
/// EPERM 100% of the time). The mask now covers the exact 17 defined rights.
pub const ALL_RIGHTS: u32 = 0x0001_FFFF;
/// Mask of restricted rights (require privilege elevation, not
/// delegable to children). `RIGHT_ADMIN` is included: it is the highest-privilege
/// right and must never propagate via delegation.
pub const PRIVILEGED_RIGHTS: u32 =
    RIGHT_GC_TRIGGER | RIGHT_IMPORT | RIGHT_SNAPSHOT_CREATE | RIGHT_ADMIN;

// ─────────────────────────────────────────────────────────────────────────────
// RightsMask — typed wrapper around the u32 bitmask
// ─────────────────────────────────────────────────────────────────────────────

/// ExoFS rights bitmask wrapped in a newtype.
///
/// Guarantees that only valid rights are manipulated.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash)]
#[repr(transparent)]
pub struct RightsMask(pub u32);

impl RightsMask {
    /// Empty mask — no rights.
    pub const NONE: Self = Self(0);
    /// All ExoFS rights.
    pub const ALL: Self = Self(ALL_RIGHTS);
    /// Read-only rights.
    pub const READ_ONLY: Self = Self(RIGHT_READ | RIGHT_STAT | RIGHT_LIST);
    /// Read + execute rights (executable files).
    pub const READ_EXEC: Self = Self(RIGHT_READ | RIGHT_STAT | RIGHT_EXEC);
    /// Full read-write rights (without rights management).
    pub const READ_WRITE: Self = Self(
        RIGHT_READ
            | RIGHT_WRITE
            | RIGHT_CREATE
            | RIGHT_DELETE
            | RIGHT_STAT
            | RIGHT_SETMETA
            | RIGHT_LIST,
    );
    /// ExoFS administrator rights (all rights).
    pub const ADMIN: Self = Self(ALL_RIGHTS);

    /// Creates a mask from raw bits.
    #[inline]
    pub fn from_bits(bits: u32) -> Self {
        // Mask only defined bits to avoid phantom rights.
        Self(bits & ALL_RIGHTS)
    }

    /// Returns raw bits for on-disk storage (in CapToken).
    #[inline]
    pub fn bits(self) -> u32 {
        self.0
    }

    /// True if this mask contains `right`.
    #[inline]
    pub fn has(self, right: u32) -> bool {
        self.0 & right == right
    }

    /// True if this mask contains ALL rights in `other`.
    #[inline]
    pub fn contains_all(self, other: RightsMask) -> bool {
        self.0 & other.0 == other.0
    }

    /// True if this mask contains AT LEAST ONE right in `other`.
    #[inline]
    pub fn contains_any(self, other: RightsMask) -> bool {
        self.0 & other.0 != 0
    }

    /// Union of two masks.
    #[inline]
    pub fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    /// Intersection of two masks.
    #[inline]
    pub fn intersect(self, other: Self) -> Self {
        Self(self.0 & other.0)
    }

    /// Subtraction: removes `other` rights from this mask.
    #[inline]
    pub fn remove(self, other: Self) -> Self {
        Self(self.0 & !other.0)
    }

    /// Adds a right to the mask.
    #[inline]
    pub fn add(&mut self, right: u32) {
        self.0 |= right & ALL_RIGHTS;
    }

    /// Revokes a right from the mask.
    #[inline]
    pub fn revoke(&mut self, right: u32) {
        self.0 &= !right;
    }

    /// True if the mask is empty (no rights).
    #[inline]
    pub fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// Number of active rights in this mask.
    #[inline]
    pub fn count(self) -> u32 {
        self.0.count_ones()
    }

    /// True if no privileged right is included.
    #[inline]
    pub fn is_unprivileged(self) -> bool {
        self.0 & PRIVILEGED_RIGHTS == 0
    }

    /// Reduces granularity to the minimum for this kind (principle of least privilege).
    ///
    /// Secrets never grant INSPECT_CONTENT or EXPORT.
    pub fn restrict_for_secret(self) -> Self {
        Self(self.0 & !(RIGHT_INSPECT_CONTENT | RIGHT_EXPORT))
    }
}

impl core::ops::BitOr for RightsMask {
    type Output = Self;
    fn bitor(self, rhs: Self) -> Self {
        self.union(rhs)
    }
}

impl core::ops::BitAnd for RightsMask {
    type Output = Self;
    fn bitand(self, rhs: Self) -> Self {
        self.intersect(rhs)
    }
}

impl core::ops::BitOrAssign for RightsMask {
    fn bitor_assign(&mut self, rhs: Self) {
        self.0 |= rhs.0;
    }
}

impl core::fmt::Display for RightsMask {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "Rights(0x{:04x})", self.0)
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Verification functions (backward compatibility with legacy API)
// ─────────────────────────────────────────────────────────────────────────────

/// Checks whether a rights bitmask includes INSPECT_CONTENT.
#[inline]
pub fn has_inspect_content(bits: u32) -> bool {
    bits & RIGHT_INSPECT_CONTENT != 0
}
/// Checks whether a bitmask includes SNAPSHOT_CREATE.
#[inline]
pub fn has_snapshot_create(bits: u32) -> bool {
    bits & RIGHT_SNAPSHOT_CREATE != 0
}
/// Checks whether a bitmask includes RELATION_CREATE.
#[inline]
pub fn has_relation_create(bits: u32) -> bool {
    bits & RIGHT_RELATION_CREATE != 0
}
/// Checks whether a bitmask includes GC_TRIGGER.
#[inline]
pub fn has_gc_trigger(bits: u32) -> bool {
    bits & RIGHT_GC_TRIGGER != 0
}
/// Checks whether a bitmask includes EXPORT.
#[inline]
pub fn has_export(bits: u32) -> bool {
    bits & RIGHT_EXPORT != 0
}
/// Checks whether a bitmask includes IMPORT.
#[inline]
pub fn has_import(bits: u32) -> bool {
    bits & RIGHT_IMPORT != 0
}
/// Checks whether a bitmask includes WRITE.
#[inline]
pub fn has_write(bits: u32) -> bool {
    bits & RIGHT_WRITE != 0
}
/// Checks whether a bitmask includes READ.
#[inline]
pub fn has_read(bits: u32) -> bool {
    bits & RIGHT_READ != 0
}
/// Checks whether a bitmask includes EXEC.
#[inline]
pub fn has_exec(bits: u32) -> bool {
    bits & RIGHT_EXEC != 0
}
/// Checks whether a bitmask includes CREATE.
#[inline]
pub fn has_create(bits: u32) -> bool {
    bits & RIGHT_CREATE != 0
}
/// Checks whether a bitmask includes DELETE.
#[inline]
pub fn has_delete(bits: u32) -> bool {
    bits & RIGHT_DELETE != 0
}

/// True if the rights combination exposes a Secret (forbidden — rule SEC-07).
///
/// No rights combination may expose the BlobId of a Secret.
/// This function is called in the syscall layer before any exposure.
#[inline]
pub fn would_expose_secret(bits: u32) -> bool {
    // INSPECT_CONTENT on a Secret = SEC-07 violation
    // Kind checking must be done by the caller
    bits & RIGHT_INSPECT_CONTENT != 0
}

// ─────────────────────────────────────────────────────────────────────────────
// RightsError — rights-management specific errors
// ─────────────────────────────────────────────────────────────────────────────

/// Errors specific to applying rights rules.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum RightsError {
    /// Required right missing from the provided mask.
    MissingRight(u32),
    /// Attempt to delegate an unheld right.
    DelegationExceeds,
    /// Rights escalation attempt denied.
    EscalationDenied,
    /// Insufficient rights for this operation on this kind.
    InsufficientForKindOp,
    /// Privileged right used without root rights.
    PrivilegedRightDenied,
    /// Rights mask contains reserved bits.
    UnknownRightBits,
}

impl core::fmt::Display for RightsError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::MissingRight(r) => write!(f, "missing right bitfield 0x{:X}", r),
            Self::DelegationExceeds => write!(f, "delegation exceeds grantor rights"),
            Self::EscalationDenied => write!(f, "rights escalation denied"),
            Self::InsufficientForKindOp => write!(f, "insufficient rights for kind+op"),
            Self::PrivilegedRightDenied => write!(f, "privileged right denied"),
            Self::UnknownRightBits => write!(f, "unknown right bits in mask"),
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// RightsPolicy — access control policy
// ─────────────────────────────────────────────────────────────────────────────

/// Rights enforcement policy.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum RightsPolicy {
    /// Strict check: any missing right = error.
    Strict,
    /// Audit mode: missing rights are logged but non-blocking.
    Audit,
    /// Permissive mode: only critical rights are checked.
    Permissive,
}

// ─────────────────────────────────────────────────────────────────────────────
// RightsValidator — centralized rights validator
// ─────────────────────────────────────────────────────────────────────────────

/// Centralized rights validator.
///
/// Encapsulates the policy and verification history.
/// All rights decisions should ideally pass through this validator
/// to ensure traceability.
#[derive(Clone, Debug)]
pub struct RightsValidator {
    /// Rights held by the caller.
    pub granted: RightsMask,
    /// Control policy.
    pub policy: RightsPolicy,
    /// Number of successful checks since creation.
    pub ok_count: u32,
    /// Number of failed checks since creation.
    pub ko_count: u32,
}

impl RightsValidator {
    /// Creates a new validator.
    pub fn new(granted: RightsMask, policy: RightsPolicy) -> Self {
        Self {
            granted,
            policy,
            ok_count: 0,
            ko_count: 0,
        }
    }

    /// Verifies that a right is present in the granted mask.
    pub fn check(&mut self, required: u32) -> Result<(), RightsError> {
        if self.granted.has(required) {
            self.ok_count = self.ok_count.saturating_add(1);
            Ok(())
        } else {
            self.ko_count = self.ko_count.saturating_add(1);
            match self.policy {
                RightsPolicy::Strict | RightsPolicy::Audit => {
                    Err(RightsError::MissingRight(required))
                }
                RightsPolicy::Permissive => {
                    // In permissive mode, only critical errors block.
                    if required & PRIVILEGED_RIGHTS != 0 {
                        Err(RightsError::PrivilegedRightDenied)
                    } else {
                        Ok(())
                    }
                }
            }
        }
    }

    /// Checks a set of rights (all required).
    pub fn check_all(&mut self, required_mask: u32) -> Result<(), RightsError> {
        if self.granted.contains_all(RightsMask(required_mask)) {
            self.ok_count = self.ok_count.saturating_add(1);
            Ok(())
        } else {
            self.ko_count = self.ko_count.saturating_add(1);
            let missing = required_mask & !self.granted.bits();
            Err(RightsError::MissingRight(missing))
        }
    }

    /// True if at least one right in the mask is present.
    pub fn check_any(&mut self, mask: u32) -> bool {
        self.granted.contains_any(RightsMask(mask))
    }

    /// Verifies that no unknown bits are present in an external mask.
    pub fn validate_external_mask(bits: u32) -> Result<(), RightsError> {
        if bits & !ALL_RIGHTS != 0 {
            return Err(RightsError::UnknownRightBits);
        }
        Ok(())
    }

    /// Failure rate × 100 (avoids f64, rule ARITH-01).
    pub fn failure_rate_x100(&self) -> u32 {
        let total = self.ok_count.saturating_add(self.ko_count);
        if total == 0 {
            return 0;
        }
        self.ko_count.saturating_mul(100) / total
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// RightsDelegation — rights delegation rules
// ─────────────────────────────────────────────────────────────────────────────

/// Result of a rights delegation attempt.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct RightsDelegation {
    /// Grantor rights (source).
    pub grantor_rights: RightsMask,
    /// Rights requested for the delegate.
    pub requested: RightsMask,
    /// Rights actually granted to the delegate.
    pub delegated: RightsMask,
    /// True if delegation is complete (requested ⊆ delegated).
    pub full: bool,
}

/// Computes delegable rights from a grantor to a grantee.
///
/// RULE: a grantor can never grant more than what it holds.
/// The result is the intersection of (requested, grantor_rights).
pub fn delegate_rights(grantor: RightsMask, requested: RightsMask) -> RightsDelegation {
    // Actually delegable rights = intersection.
    let delegated = grantor.intersect(requested);
    let full = delegated == requested;
    RightsDelegation {
        grantor_rights: grantor,
        requested,
        delegated,
        full,
    }
}

/// Checks whether a delegation is valid (no escalation).
///
/// Returns an error if the requester attempts to obtain more than the grantor holds.
pub fn check_delegation(
    grantor: RightsMask,
    requested: RightsMask,
) -> Result<RightsMask, RightsError> {
    if !grantor.contains_all(requested) {
        return Err(RightsError::DelegationExceeds);
    }
    Ok(requested)
}

// ─────────────────────────────────────────────────────────────────────────────
// Rights inheritance (parent -> child in a PathIndex)
// ─────────────────────────────────────────────────────────────────────────────

/// Computes rights inherited by a child object from its parent PathIndex.
///
/// Inheritance applies an automatic restriction:
///   - Privileged rights (GC_TRIGGER, IMPORT) are not inherited.
///   - Administrative rights (CHOWN, CHMOD) are preserved.
///   - Intersection with `allowed_mask` is applied.
pub fn inherit_rights(parent_rights: RightsMask, allowed_mask: RightsMask) -> RightsMask {
    // Strip non-inherited privileged rights.
    let filtered = parent_rights.remove(RightsMask(PRIVILEGED_RIGHTS));
    filtered.intersect(allowed_mask)
}

/// Minimum rights to read-access an object of a given kind.
///
/// Secret -> READ alone is not enough, INSPECT_CONTENT required.
pub fn minimum_read_rights(kind: crate::fs::exofs::core::object_kind::ObjectKind) -> RightsMask {
    use crate::fs::exofs::core::object_kind::ObjectKind;
    match kind {
        ObjectKind::Secret => RightsMask(RIGHT_READ | RIGHT_INSPECT_CONTENT),
        ObjectKind::Code => RightsMask(RIGHT_READ | RIGHT_EXEC),
        ObjectKind::PathIndex => RightsMask(RIGHT_LIST),
        _ => RightsMask(RIGHT_READ),
    }
}

/// Minimum rights to write to an object of a given kind.
pub fn minimum_write_rights(kind: crate::fs::exofs::core::object_kind::ObjectKind) -> RightsMask {
    use crate::fs::exofs::core::object_kind::ObjectKind;
    match kind {
        ObjectKind::PathIndex => RightsMask(RIGHT_WRITE | RIGHT_CREATE),
        ObjectKind::Secret => RightsMask(RIGHT_WRITE | RIGHT_SETMETA),
        _ => RightsMask(RIGHT_WRITE),
    }
}

/// Minimum rights to delete an object of a given kind.
pub fn minimum_delete_rights(kind: crate::fs::exofs::core::object_kind::ObjectKind) -> RightsMask {
    use crate::fs::exofs::core::object_kind::ObjectKind;
    match kind {
        ObjectKind::Secret => RightsMask(RIGHT_DELETE | RIGHT_SETMETA),
        ObjectKind::PathIndex => RightsMask(RIGHT_DELETE | RIGHT_WRITE),
        _ => RightsMask(RIGHT_DELETE),
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// RightsAuditEntry — security audit log entry
// ─────────────────────────────────────────────────────────────────────────────

/// Audit entry for a rights decision.
///
/// Recorded in the kernel security log for forensic analysis.
#[repr(C)]
#[derive(Copy, Clone, Debug)]
pub struct RightsAuditEntry {
    /// Epoch in which the decision occurred.
    pub epoch_id: u64,
    /// Requested rights.
    pub requested: u32,
    /// Granted rights.
    pub granted: u32,
    /// Action approved (1) or denied (0).
    pub allowed: u8,
    /// Kind of the concerned object.
    pub object_kind: u8,
    /// Reserved for alignment.
    pub _reserved: [u8; 2],
}

impl RightsAuditEntry {
    /// Creates an approved audit entry.
    pub fn approved(epoch: u64, requested: u32, granted: u32, kind: u8) -> Self {
        Self {
            epoch_id: epoch,
            requested,
            granted,
            allowed: 1,
            object_kind: kind,
            _reserved: [0; 2],
        }
    }
    /// Creates a denied audit entry.
    pub fn denied(epoch: u64, requested: u32, granted: u32, kind: u8) -> Self {
        Self {
            epoch_id: epoch,
            requested,
            granted,
            allowed: 0,
            object_kind: kind,
            _reserved: [0; 2],
        }
    }
    /// True if the decision was a denial.
    pub fn is_denied(self) -> bool {
        self.allowed == 0
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Full rights + kind + operation verification
// ─────────────────────────────────────────────────────────────────────────────

/// Verifies rights for a kind × op operation against the provided mask.
///
/// Centralized entry point for the syscall layer.
/// Combines the kind × op minimum_rights matrix with the granted mask.
pub fn check_rights_for_kind_op(
    mask: RightsMask,
    kind: crate::fs::exofs::core::object_kind::ObjectKind,
    op: crate::fs::exofs::core::object_kind::KindOperation,
) -> Result<(), RightsError> {
    use crate::fs::exofs::core::object_kind::KindOperation;
    let required = match op {
        KindOperation::Read => minimum_read_rights(kind).bits(),
        KindOperation::Write => minimum_write_rights(kind).bits(),
        KindOperation::Delete => minimum_delete_rights(kind).bits(),
        KindOperation::Exec => RIGHT_EXEC,
        KindOperation::List => RIGHT_LIST,
        KindOperation::AddChild => RIGHT_WRITE | RIGHT_CREATE,
        KindOperation::RemoveChild => RIGHT_WRITE | RIGHT_DELETE,
        KindOperation::Snapshot => RIGHT_SNAPSHOT_CREATE,
        KindOperation::Stat => RIGHT_STAT,
    };
    if mask.bits() & required != required {
        return Err(RightsError::MissingRight(required & !mask.bits()));
    }
    Ok(())
}

/// Detects a rights escalation attempt.
///
/// Returns an error if `new_mask` contains rights absent from `current`.
pub fn detect_escalation(current: RightsMask, new_mask: RightsMask) -> Result<(), RightsError> {
    if new_mask.bits() & !current.bits() != 0 {
        return Err(RightsError::EscalationDenied);
    }
    Ok(())
}

#[cfg(test)]
mod tier0_admin_tests {
    use super::*;

    /// FIX-SEC-T0.1: RIGHT_ADMIN must be a defined, valid, and constructible right.
    #[test]
    fn admin_is_within_all_rights() {
        assert_eq!(
            ALL_RIGHTS & RIGHT_ADMIN,
            RIGHT_ADMIN,
            "ADMIN doit être dans ALL_RIGHTS"
        );
        // The 17 defined rights = bits 0..=16, exact.
        assert_eq!(ALL_RIGHTS, 0x0001_FFFF);
    }

    /// `from_bits` must no longer strip admin.
    #[test]
    fn from_bits_preserves_admin() {
        let m = RightsMask::from_bits(RIGHT_ADMIN);
        assert!(m.has(RIGHT_ADMIN), "from_bits doit conserver RIGHT_ADMIN");
    }

    /// An external mask containing admin is now valid.
    #[test]
    fn external_mask_with_admin_is_valid() {
        assert!(RightsValidator::validate_external_mask(RIGHT_ADMIN).is_ok());
        // An undefined bit (17) remains invalid.
        assert!(RightsValidator::validate_external_mask(1 << 17).is_err());
    }

    /// Admin is privileged and non-delegable to children.
    #[test]
    fn admin_is_privileged_and_not_inherited() {
        assert_eq!(PRIVILEGED_RIGHTS & RIGHT_ADMIN, RIGHT_ADMIN);
        let parent = RightsMask::from_bits(RIGHT_READ | RIGHT_ADMIN);
        let inherited = inherit_rights(parent, RightsMask::ALL);
        assert!(!inherited.has(RIGHT_ADMIN), "admin ne doit pas s'hériter");
        assert!(inherited.has(RIGHT_READ), "les droits normaux s'héritent");
    }

    /// RightsMask::ADMIN actually contains RIGHT_ADMIN (was false before the fix).
    #[test]
    fn admin_rightsmask_contains_admin() {
        assert!(RightsMask::ADMIN.has(RIGHT_ADMIN));
    }
}
