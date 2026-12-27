// kernel/src/memory/protection/nx.rs
//
// NX (No-Execute) bit management — EFER.NXE activation + strict
// enforcement per memory zone.
//
// References: Intel SDM Vol.3A § 4.6 — "Access Rights"; AMD APM Vol.2 § 5.6.
//
// Exo-OS architecture rules:
//   LAYER 0 — no dependency on scheduler/, process/, ipc/, fs/.
//   All MSR accesses go through inline `asm!`.
//   No std; spin = "0.9" only for locks.

use core::sync::atomic::{AtomicBool, Ordering};

// ─────────────────────────────────────────────────────────────────────────────
// Internal constants
// ─────────────────────────────────────────────────────────────────────────────

/// Bit 11 of MSR_EFER = NXE (No-Execute Enable).
const EFER_NXE_BIT: u64 = 1 << 11;
/// MSR EFER number.
const MSR_EFER: u32 = 0xC000_0080;

// ─────────────────────────────────────────────────────────────────────────────
// Subsystem state
// ─────────────────────────────────────────────────────────────────────────────

/// `true` once EFER.NXE is enabled on the BSP.
static NX_ENABLED: AtomicBool = AtomicBool::new(false);

// ─────────────────────────────────────────────────────────────────────────────
// Read / write MSR EFER via arch::x86_64::cpu::msr
// ─────────────────────────────────────────────────────────────────────────────

/// Reads the MSR identified by `msr`.
///
/// # Safety
/// Must be executed in CPL 0 (ring 0).
#[inline(always)]
unsafe fn rdmsr(msr: u32) -> u64 {
    crate::arch::x86_64::cpu::msr::read_msr(msr)
}

/// Writes `val` into the MSR identified by `msr`.
///
/// # Safety
/// Must be executed in CPL 0. Modifying EFER incorrectly can render the CPU unusable.
#[inline(always)]
unsafe fn wrmsr(msr: u32, val: u64) {
    crate::arch::x86_64::cpu::msr::write_msr(msr, val);
}

// ─────────────────────────────────────────────────────────────────────────────
// Public API
// ─────────────────────────────────────────────────────────────────────────────

/// Enables `EFER.NXE` on current CPU.
///
/// Must be called on **each** CPU (BSP then APs) before activating
/// NX page tables. Idempotent: if already enabled, increments `redundant_enable`.
///
/// # Safety
/// Must be executed in CPL 0 with interrupts disabled if page table
/// switch follows immediately.
pub unsafe fn enable_nx() {
    let efer = rdmsr(MSR_EFER);
    if efer & EFER_NXE_BIT != 0 {
        return;
    }
    wrmsr(MSR_EFER, efer | EFER_NXE_BIT);
    NX_ENABLED.store(true, Ordering::Release);
}

/// Verifies that EFER.NXE is active on current CPU.
///
/// # Safety
/// CPL 0.
#[inline]
pub unsafe fn is_nx_active() -> bool {
    rdmsr(MSR_EFER) & EFER_NXE_BIT != 0
}

/// NX subsystem initialization.
/// Must be first function called on BSP before mapping final page tables.
///
/// # Safety
/// CPL 0, interrupts disabled recommended.
pub unsafe fn init() {
    enable_nx();
    // Post-activation consistency check.
    debug_assert!(is_nx_active(), "NX: EFER.NXE non actif après enable_nx()");
}
