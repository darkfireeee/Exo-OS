//! # security/capability/verify.rs — The one place where a token is checked
//!
//! `Ok` means that the object of the token is in the table, that its generation is the one of the table (it was not revoked),
//! and that its rights cover what is asked. Whatever is wrong, all is compared and the answer is `Denied`: it does not say
//! which objects exist.

use super::rights::Rights;
use super::table::CapTable;
use super::token::{CapObjectType, CapToken};
use subtle::{Choice, ConstantTimeEq};

// ─────────────────────────────────────────────────────────────────────────────
// CapError — Verification and revocation errors
// ─────────────────────────────────────────────────────────────────────────────

/// Error returned by `verify()` and `revoke()`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CapError {
    /// The object to revoke is not in the table.
    ObjectNotFound,
    /// The table is full.
    TableFull,
    /// The token does not give what is asked.
    Denied,
}

impl core::fmt::Display for CapError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::ObjectNotFound => write!(f, "capability: object not found"),
            Self::TableFull => write!(f, "capability: table full"),
            Self::Denied => write!(f, "capability: denied"),
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// verify — SINGLE verification entry point (v6)
// ─────────────────────────────────────────────────────────────────────────────

/// Checks `token`: the same comparisons for an object that is not there, one that was revoked, and rights that
/// are too few.
#[inline]
pub fn verify(table: &CapTable, token: CapToken, required_rights: Rights) -> Result<(), CapError> {
    // 1. "invalid token" case follows same path as other
    //    denials to equalize timing (CAP-05).
    let token_invalid = token.is_invalid();

    // 2. Lookup — identical path whether entry found or not.
    let entry_opt = table.get(token.object_id());

    // 3. Sentinel values: same comparisons if entry is absent.
    //    u32::MAX can never be a valid generation (monotonic counter).
    //    Rights::empty() will never satisfy contains(required) if required != 0.
    let stored_gen = entry_opt.as_ref().map(|e| e.generation).unwrap_or(u32::MAX);
    let stored_rights = entry_opt
        .as_ref()
        .map(|e| e.rights)
        .unwrap_or(Rights::empty());
    let entry_found = Choice::from(entry_opt.is_some() as u8);

    // 4. Both comparisons are ALWAYS performed — no short-circuit evaluation.
    let gen_ok = stored_gen.ct_eq(&token.generation());
    let rights_ok = stored_rights.contains_ct(required_rights);
    let access_ok = entry_found & gen_ok & rights_ok;

    // 5. Unified result — Denied in ALL failure cases (CAP-05).
    if token_invalid | !bool::from(access_ok) {
        return Err(CapError::Denied);
    }

    Ok(())
}

/// Verifies token AND expected object type in a single call.
#[inline]
pub fn verify_typed(
    table: &CapTable,
    token: CapToken,
    required: Rights,
    expected_type: CapObjectType,
) -> Result<(), CapError> {
    verify(table, token, required)?;
    let is_of_type = table.get(token.object_id()).is_some_and(|entry| entry.type_tag == expected_type);
    is_of_type.then_some(()).ok_or(CapError::Denied)
}
