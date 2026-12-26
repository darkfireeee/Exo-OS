//! # arch/x86_64/spectre/ssbd.rs — Speculative Store Bypass Disable (Spectre v4)
//!
//! SSBD prevents the CPU from speculatively executing loads after stores
//! whose address is not yet resolved.
//!
//! ## Implementation
//! Via `MSR_IA32_SPEC_CTRL` bit 2 (SSBD) or via AMD VIRT_SPEC_CTRL.
//! Configured per-thread (certain processes do not need it → performance).

use core::sync::atomic::{AtomicBool, Ordering};

static SSBD_SYSTEM_ENABLED: AtomicBool = AtomicBool::new(false);
static SSBD_AMD_MODE: AtomicBool = AtomicBool::new(false);

/// Initializes SSBD at system level
pub fn init_ssbd() {
    let features = super::super::cpu::features::cpu_features();

    // If the CPU is not vulnerable (ssb_no) or does not support SSBD (!has_ssbd), nothing to do.
    if features.ssb_no() || !features.has_ssbd() {
        return;
    }

    // AMD mode: VIRT_SPEC_CTRL
    if features.has_virt_ssbd() {
        SSBD_AMD_MODE.store(true, Ordering::Release);
    }

    SSBD_SYSTEM_ENABLED.store(true, Ordering::Release);
}
