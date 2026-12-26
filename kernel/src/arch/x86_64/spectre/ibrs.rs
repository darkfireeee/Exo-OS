//! # arch/x86_64/spectre/ibrs.rs — IBRS / IBPB / STIBP (Spectre variant 2/3a)
//!
//! - **IBRS** (Indirect Branch Restricted Speculation): restricts indirect branch
//!   prediction. ENHANCED_IBRS mode if available (permanent).
//! - **IBPB** (Indirect Branch Predictor Barrier): flushes branch predictor.
//!   Must be issued during kernel → userspace transition (different process).
//! - **STIBP** (Single Thread Indirect Branch Predictors): isolates HyperThreads.

use super::super::cpu::msr::{
    self, MSR_IA32_SPEC_CTRL, SPEC_CTRL_IBRS, SPEC_CTRL_STIBP,
};
use core::sync::atomic::{AtomicBool, Ordering};

static IBRS_ENABLED: AtomicBool = AtomicBool::new(false);
static STIBP_ENABLED: AtomicBool = AtomicBool::new(false);
static EIBRS_ACTIVE: AtomicBool = AtomicBool::new(false); // Enhanced IBRS (permanent)

/// Initializes IBRS/STIBP mitigations
///
/// Called from `apply_mitigations_bsp/ap()`.
pub fn init_ibrs() {
    let features = super::super::cpu::features::cpu_features();
    if !features.has_spec_ctrl() {
        return;
    }

    // Enhanced IBRS (always enabled, no need to re-enable on each switch)
    if features.ibrs_all() {
        // SAFETY: MSR_IA32_SPEC_CTRL bit IBRS — available (CPUID 7.0 EDX[26])
        unsafe {
            msr::set_msr_bits(MSR_IA32_SPEC_CTRL, SPEC_CTRL_IBRS);
        }
        EIBRS_ACTIVE.store(true, Ordering::Release);
        IBRS_ENABLED.store(true, Ordering::Release);
    } else if features.has_ibrs() {
        IBRS_ENABLED.store(true, Ordering::Release);
        // Classic IBRS: enabled/disabled on each kernel/user switch
        // Currently: global activation (acceptable performance penalty)
        // SAFETY: MSR_IA32_SPEC_CTRL write from Ring 0
        unsafe {
            msr::set_msr_bits(MSR_IA32_SPEC_CTRL, SPEC_CTRL_IBRS);
        }
    }

    // STIBP: enable if CPU SMT and STIBP available
    if features.has_stibp() {
        // SAFETY: MSR_IA32_SPEC_CTRL bit STIBP
        unsafe {
            msr::set_msr_bits(MSR_IA32_SPEC_CTRL, SPEC_CTRL_STIBP);
        }
        STIBP_ENABLED.store(true, Ordering::Release);
    }
}

/// Enables IBRS manually (non-enhanced mode — called on kernel return from user)
#[inline]
pub fn apply_ibrs() {
    if EIBRS_ACTIVE.load(Ordering::Relaxed) {
        return;
    } // Enhanced IBRS always active
    if !IBRS_ENABLED.load(Ordering::Relaxed) {
        return;
    }
    // SAFETY: MSR write from Ring 0 — switch mitigation sequence
    unsafe {
        msr::set_msr_bits(MSR_IA32_SPEC_CTRL, SPEC_CTRL_IBRS);
    }
}
