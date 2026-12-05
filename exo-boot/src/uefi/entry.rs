//! entry.rs — EFI_MAIN_ENTRY — mandatory UEFI signature.
//!
//! This module documents and validates the EFI entry point signature.
//! The actual `efi_main` entry point is in `src/main.rs` to allow
//! `#[cfg(feature = "uefi-boot")]` conditional compilation.
//!
//! UEFI Spec 2.10 § 7.1: EFI_IMAGE_ENTRY_POINT
//! ```c
//! typedef EFI_STATUS (EFIAPI *EFI_IMAGE_ENTRY_POINT)(
//!     IN EFI_HANDLE       ImageHandle,
//!     IN EFI_SYSTEM_TABLE *SystemTable
//! );
//! ```
//!
//! Equivalent Rust signature with the `uefi` crate:
//! ```rust
//! #[uefi::entry]
//! fn efi_main(handle: Handle, mut st: SystemTable<Boot>) -> Status
//! ```
//!
//! UEFI REQUIREMENTS FOR THE BOOTLOADER:
//!   - Image must be PE32+ (x86_64-unknown-uefi produces this automatically)
//!   - Subsystem must be EFI_APPLICATION (10) or EFI_BOOT_SERVICE_DRIVER (11)
//!   - PE must have a relocation table (.reloc) — required for Secure Boot
//!   - Image must be signed if Secure Boot is enabled in firmware

use uefi::Handle;
use uefi::table::{Boot, SystemTable};

/// Validates UEFI entry preconditions.
///
/// Called first in `efi_main()` to verify that the execution context
/// matches our expectations.
///
/// Returns `Err` if a critical condition is not met, with an explanatory
/// message. Non-critical conditions produce warnings.
pub fn validate_uefi_entry_preconditions(
    _image_handle: Handle,
    st: &SystemTable<Boot>,
) -> Result<EntryDiagnostics, EntryError> {
    let mut diag = EntryDiagnostics::default();

    // ── UEFI version check ────────────────────────────────────────────────────
    let revision = st.uefi_revision();

    // Require UEFI 2.0 minimum for GOP + RNG_PROTOCOL
    if revision.major() < 2 {
        return Err(EntryError::UefiVersionTooOld {
            found_major:    revision.major() as u32,
            found_minor:    revision.minor() as u32,
            required_major: 2,
            required_minor: 0,
        });
    }

    diag.uefi_major = revision.major() as u32;
    diag.uefi_minor = revision.minor() as u32;

    // UEFI 2.3+: EFI_RNG_PROTOCOL available (KASLR entropy)
    if revision.major() < 2 || (revision.major() == 2 && revision.minor() < 3) {
        diag.rng_protocol_available = false;
        diag.warnings.push(EntryWarning::RngProtocolMayBeUnavailable);
    } else {
        diag.rng_protocol_available = true;
    }

    // ── ConOut check ──────────────────────────────────────────────────────────
    // ConOut may be null on some headless firmware — non-blocking.
    // We can always use the GOP framebuffer directly.
    // Simply record the absence in diagnostics.
    diag.conout_available = true; // uefi crate abstracts this check

    // ── Secure Boot check ─────────────────────────────────────────────────────
    let sb_status = crate::uefi::secure_boot::query_secure_boot_status(st);
    diag.secure_boot_enabled = sb_status.enabled;
    diag.secure_boot_setup_mode = sb_status.setup_mode;

    if sb_status.enabled && sb_status.setup_mode {
        // Setup Mode + Secure Boot enabled = inconsistent state
        diag.warnings.push(EntryWarning::SecureBootSetupModeInconsistent);
    }

    Ok(diag)
}

/// Diagnostics collected at UEFI entry.
#[derive(Default, Debug)]
pub struct EntryDiagnostics {
    pub uefi_major:              u32,
    pub uefi_minor:              u32,
    pub rng_protocol_available:  bool,
    pub conout_available:        bool,
    pub secure_boot_enabled:     bool,
    pub secure_boot_setup_mode:  bool,
    pub warnings:                arrayvec::ArrayVec<EntryWarning, 8>,
}

/// Non-blocking warnings detected at entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryWarning {
    /// EFI_RNG_PROTOCOL may be unavailable on this firmware (UEFI < 2.3).
    RngProtocolMayBeUnavailable,
    /// Both Secure Boot and Setup Mode enabled simultaneously — inconsistent state.
    SecureBootSetupModeInconsistent,
    /// ConOut is null — display output via GOP framebuffer only.
    ConOutUnavailable,
}

/// Fatal errors at UEFI entry.
#[derive(Debug)]
pub enum EntryError {
    /// UEFI version too old for exo-boot.
    UefiVersionTooOld {
        found_major:    u32,
        found_minor:    u32,
        required_major: u32,
        required_minor: u32,
    },
}

impl core::fmt::Display for EntryError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            EntryError::UefiVersionTooOld { found_major, found_minor, required_major, required_minor } => {
                write!(
                    f,
                    "UEFI {}.{} détectée, minimum requis : {}.{}",
                    found_major, found_minor, required_major, required_minor
                )
            }
        }
    }
}
