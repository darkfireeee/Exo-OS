// kernel/src/memory/protection/umip.rs
//
// UMIP - User-Mode Instruction Prevention.
//
// CR4.UMIP makes SGDT, SIDT, SLDT, SMSW, and STR fault in CPL > 0.  The
// protection is per-CPU and must be enabled alongside the other CR4 hardening
// bits during BSP/AP protection init.

use core::sync::atomic::{AtomicBool, Ordering};

/// CR4 bit 11 - UMIP.
pub const CR4_UMIP_BIT: u64 = 1 << 11;

static UMIP_ACTIVE: AtomicBool = AtomicBool::new(false);

#[inline(always)]
unsafe fn read_cr4() -> u64 {
    crate::arch::x86_64::read_cr4()
}

#[inline(always)]
unsafe fn write_cr4(val: u64) {
    crate::arch::x86_64::write_cr4(val);
}

#[inline]
pub fn umip_supported() -> bool {
    crate::arch::x86_64::cpu::features::cpu_features_or_none()
        .is_some_and(|features| features.has_umip())
}

/// Enables UMIP on the current CPU when the feature is present.
///
/// # Safety
/// Must run at CPL 0 on the target CPU.
pub unsafe fn enable_umip() {
    if !umip_supported() {
        return;
    }

    let cr4 = read_cr4();
    if cr4 & CR4_UMIP_BIT != 0 {
        UMIP_ACTIVE.store(true, Ordering::Release);
        return;
    }

    write_cr4(cr4 | CR4_UMIP_BIT);
    UMIP_ACTIVE.store(true, Ordering::Release);
}

/// Initializes UMIP on the current CPU.
///
/// # Safety
/// Must run at CPL 0.
pub unsafe fn init() {
    enable_umip();
}
