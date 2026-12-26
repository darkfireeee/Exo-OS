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
/// Right to inspect the content hash (exposes BlobId, except Secret — rule SEC-07).
pub const RIGHT_INSPECT_CONTENT: u32 = 1 << 10;
/// Right to create a permanent snapshot of the current epoch.
pub const RIGHT_SNAPSHOT_CREATE: u32 = 1 << 11;
/// Right to create a typed relation between objects.
pub const RIGHT_RELATION_CREATE: u32 = 1 << 12;
/// Right to manually trigger GC.
pub const RIGHT_GC_TRIGGER: u32 = 1 << 13;
/// Retired — was SYS_EXOFS_IMPORT_OBJECT (517). Bit reserved, do not reuse.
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
// Full rights + kind + operation verification
// ─────────────────────────────────────────────────────────────────────────────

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
}
