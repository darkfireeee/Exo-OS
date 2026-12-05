//! secure_boot.rs — UEFI Secure Boot verification for exo-boot.
//!
//! RULE BOOT-02 (DOC10):
//!   "NEVER load an unsigned kernel if Secure Boot is active."
//!
//! Two verification levels:
//!
//!   1. Native UEFI Secure Boot:
//!      The firmware verifies the bootloader signature itself via db (Signature Database).
//!      Exo-boot is signed with a key included in the firmware db.
//!      → Handled by firmware, transparent to the bootloader's Rust code.
//!
//!   2. Bootloader → kernel chain of trust (ED25519):
//!      Exo-boot verifies the Ed25519 signature of the ELF kernel before any loading.
//!      The public key is EMBEDDED in the bootloader binary at compile time.
//!      → Implemented in kernel_loader/verify.rs, orchestrated from here.
//!
//! EFI variables used:
//!   - `SecureBoot` (8be4df61-…): 1 = Secure Boot active
//!   - `SetupMode`  (8be4df61-…): 1 = Setup mode (no verification)

use uefi::table::{Boot, SystemTable};
use uefi::table::runtime::VariableVendor;
use uefi::cstr16;

/// Secure Boot status read from EFI variables.
#[derive(Debug, Clone, Copy, Default)]
pub struct SecureBootStatus {
    /// `true` if the UEFI variable `SecureBoot` = 1.
    pub enabled:    bool,
    /// `true` if the UEFI variable `SetupMode` = 1.
    /// Setup Mode = keys are not configured yet, PK absent.
    pub setup_mode: bool,
    /// `true` if the `AuditMode` variable = 1 (log only, no blocking).
    pub audit_mode: bool,
    /// `true` if the `DeployedMode` variable = 1 (hardened lockdown).
    pub deployed_mode: bool,
}

impl SecureBootStatus {
    /// Secure Boot is effectively active AND keys are configured.
    /// This is the condition required to enforce kernel verification.
    #[inline]
    pub fn is_enforcing(&self) -> bool {
        self.enabled && !self.setup_mode && !self.audit_mode
    }
}

/// Queries UEFI firmware to determine Secure Boot status.
///
/// Reads the EFI variables `SecureBoot`, `SetupMode`, `AuditMode`, `DeployedMode`.
/// Never panics: if a variable cannot be read, it is assumed absent (false).
pub fn query_secure_boot_status(st: &SystemTable<Boot>) -> SecureBootStatus {
    let rt = st.runtime_services();
    let mut status = SecureBootStatus::default();

    // Read `SecureBoot` variable
    let mut buf = [0u8; 1];
    if let Ok((data, _)) = rt.get_variable(
        cstr16!("SecureBoot"),
        &VariableVendor::GLOBAL_VARIABLE,
        &mut buf,
    ) {
        status.enabled = data.first().copied().unwrap_or(0) == 1;
    }

    // Read `SetupMode`
    if let Ok((data, _)) = rt.get_variable(
        cstr16!("SetupMode"),
        &VariableVendor::GLOBAL_VARIABLE,
        &mut buf,
    ) {
        status.setup_mode = data.first().copied().unwrap_or(0) == 1;
    }

    // Read `AuditMode` (UEFI 2.6+)
    if let Ok((data, _)) = rt.get_variable(
        cstr16!("AuditMode"),
        &VariableVendor::GLOBAL_VARIABLE,
        &mut buf,
    ) {
        status.audit_mode = data.first().copied().unwrap_or(0) == 1;
    }

    // Read `DeployedMode` (UEFI 2.6+)
    if let Ok((data, _)) = rt.get_variable(
        cstr16!("DeployedMode"),
        &VariableVendor::GLOBAL_VARIABLE,
        &mut buf,
    ) {
        status.deployed_mode = data.first().copied().unwrap_or(0) == 1;
    }

    status
}

// The enforcement POLICY (reject vs warn based on the signature verdict,
// UEFI Secure Boot state, and `secure_boot_required`) now lives in
// `kernel_loader::verify::decide` — shared across BOTH UEFI and BIOS paths, and
// driven by an HONEST signature verdict (exo-verity), not by a boolean
// that could evaluate to "valid" without checking anything. This module now only
// exposes READING the UEFI Secure Boot state (`query_secure_boot_status`), used
// to compute `uefi_sb_enforcing`.
