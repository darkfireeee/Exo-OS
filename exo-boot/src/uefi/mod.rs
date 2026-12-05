//! uefi/ — UEFI boot path of the Exo-OS bootloader.
//!
//! This module groups all interactions with UEFI firmware:
//! - EFI entry point (entry.rs)
//! - Boot Services wrappers (services.rs)
//! - Secure Boot chain-of-trust verification (secure_boot.rs)
//! - ExitBootServices with point-of-no-return tracking (exit.rs)
//! - UEFI protocols used (protocols/)
//!
//! ARCHITECTURAL RULES (DOC10/BOOT-*):
//!   BOOT-01: Exo-boot is a separate binary from the kernel — zero shared code.
//!   BOOT-02: Ed25519 signature verified BEFORE any kernel loading.
//!   BOOT-06: ExitBootServices = point of no return — no Boot Services afterward.

pub mod entry;
pub mod exit;
pub mod nvram;
pub mod protocols;
pub mod secure_boot;
pub mod services;
