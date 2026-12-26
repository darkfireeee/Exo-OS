// kernel/src/security/exonmi.rs
//
// ═══════════════════════════════════════════════════════════════════════════════
// ExoNmi — Progressive NMI Watchdog (ExoShield v1.0 Module 9)
// ═══════════════════════════════════════════════════════════════════════════════
//
// ExoNmi is a progressive 3-strike watchdog that monitors scheduler liveness.
// If the scheduler does not ping ExoNmi within N ticks, the watchdog triggers
// a HANDOFF to ExoPhoenix (Kernel B).
//
// Architecture :
//   • 3-strike system : avoids false positives (one missed tick = normal,
//     3 missed ticks = probable compromise)
//   • ping()  : resets the counter (called by the scheduler tick)
//   • tick()  : increments the counter; if threshold reached → HANDOFF via SSR
//   • arm_watchdog(timeout_ms) : configures the APIC timer as one-shot
//
// ISR-SAFE :
//   • No allocation (no_alloc)
//   • No blocking locks (atomics only)
//   • Direct SSR access (write Release, no blocking reads)
//
// REFERENCES :
//   ExoShield_v1_Production.md — MODULE 9 : ExoNmi
// ═══════════════════════════════════════════════════════════════════════════════

use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

use crate::arch::x86_64::apic::local_apic::{self, LapicTimerOwner};
use crate::arch::x86_64::cpu::msr;
use crate::arch::x86_64::cpu::tsc;

// ─────────────────────────────────────────────────────────────────────────────
// Constants
// ─────────────────────────────────────────────────────────────────────────────

/// Number of strikes (missed ticks) before HANDOFF.
const STRIKE_THRESHOLD: u32 = 3;

/// Value written to HANDOFF_FLAG in the SSR to request a freeze.
const HANDOFF_FREEZE_REQ: u64 = 1;

// ─────────────────────────────────────────────────────────────────────────────
// LAPIC Timer — MMIO registers (offsets from LAPIC base)
// ─────────────────────────────────────────────────────────────────────────────

/// LVT Timer Register offset.
const LAPIC_LVT_TIMER: u32 = 0x320;
/// Initial Count Register offset.
const LAPIC_TIMER_ICR: u32 = 0x380;

/// One-shot mode for the LVT timer (bits [17:16] = 00).
const LVT_TIMER_ONESHOT: u32 = 0x0000_0000;
/// Mask bit to disable the timer IRQ (bit 16).
const LVT_TIMER_MASKED: u32 = 0x0001_0000;

/// Default NMI watchdog period.
pub const NMI_WATCHDOG_PERIOD_MS: u64 = 200;
const _: () = assert!(
    NMI_WATCHDOG_PERIOD_MS > 0 && NMI_WATCHDOG_PERIOD_MS <= 1_000,
    "ExoNmi watchdog period must stay in [1, 1000] ms"
);

#[cfg(test)]
const WATCHDOG_TIMEOUT_MIN_MS: u64 = NMI_WATCHDOG_PERIOD_MS;
#[cfg(test)]
const WATCHDOG_TIMEOUT_MAX_MS: u64 = 30_000;

// ─────────────────────────────────────────────────────────────────────────────
// Global ExoNmi state — atomics only (ISR-safe)
// ─────────────────────────────────────────────────────────────────────────────

/// Strike counter (0 = OK, STRIKE_THRESHOLD = HANDOFF).
static STRIKE_COUNT: AtomicU32 = AtomicU32::new(0);

/// Total missed ticks (cumulative, for statistics).
static MISSED_COUNT: AtomicU64 = AtomicU64::new(0);

/// Last TSC at which ping() was called.
static LAST_PING_TSC: AtomicU64 = AtomicU64::new(0);

/// Watchdog armed (arm_watchdog called).
static WATCHDOG_ARMED: AtomicBool = AtomicBool::new(false);

/// Virtual LAPIC base for MMIO timer access.
/// Set by exonmi_init() from MSR_IA32_APIC_BASE.
static LAPIC_VIRT_BASE: AtomicU64 = AtomicU64::new(0);

/// Configured timeout in milliseconds (stored by arm_watchdog).
static CONFIGURED_TIMEOUT_MS: AtomicU64 = AtomicU64::new(0);

/// Cached APIC timer initial count for the configured timeout.
/// Written by arm_watchdog(), read by tick() and ping() for timer reload.
/// Avoids recalculating frequency in ISR context.
static CACHED_INITIAL_COUNT: AtomicU32 = AtomicU32::new(0);

#[cfg(test)]
#[inline(always)]
fn normalize_timeout_ms(timeout_ms: u64) -> u64 {
    timeout_ms.clamp(WATCHDOG_TIMEOUT_MIN_MS, WATCHDOG_TIMEOUT_MAX_MS)
}

// ─────────────────────────────────────────────────────────────────────────────
// LAPIC MMIO helpers
// ─────────────────────────────────────────────────────────────────────────────

/// Writes a u32 to a LAPIC MMIO register.
///
/// # Safety
/// The LAPIC must be mapped in virtual memory and the offset must be valid.
#[inline]
// SAFETY: validated low-level operation — see block documentation.
unsafe fn lapic_write32(offset: u32, val: u32) {
    local_apic::lapic_write(offset, val);
}

// ─────────────────────────────────────────────────────────────────────────────
// Timer reload helper
// ─────────────────────────────────────────────────────────────────────────────

/// Reloads the APIC one-shot timer with the cached initial count.
///
/// Called from ping() and tick() to restart the timer for the next period.
/// If no cached count is available (0), the reload is silently skipped —
/// arm_watchdog() must have been called first.
///
/// # Safety
/// The LAPIC must be initialized and mapped.
#[inline]
// SAFETY: validated low-level operation — see block documentation.
unsafe fn reload_timer() {
    let count = CACHED_INITIAL_COUNT.load(Ordering::Relaxed);
    if count > 0 {
        lapic_write32(LAPIC_TIMER_ICR, count);
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Public API
// ─────────────────────────────────────────────────────────────────────────────

/// Initializes ExoNmi — called from security_init().
///
/// Reads the LAPIC physical base from MSR_IA32_APIC_BASE, converts to virtual,
/// and masks the timer. The watchdog is NOT armed after init (call arm_watchdog()
/// separately).
pub fn exonmi_init() {
    // Read the LAPIC physical base address from MSR
    // SAFETY: validated low-level operation — see block documentation.
    let apic_base_phys = unsafe { msr::read_msr(msr::MSR_IA32_APIC_BASE) } & 0xFFFF_F000;
    // Convert to virtual address
    let apic_base_virt =
        crate::memory::phys_to_virt(crate::memory::core::PhysAddr::new(apic_base_phys)).as_u64();
    LAPIC_VIRT_BASE.store(apic_base_virt, Ordering::Release);

    if local_apic::claim_lapic_timer(LapicTimerOwner::ExoNmiWatchdog) {
        // Ensure the timer is masked while ExoNmi owns it.
        // SAFETY: validated low-level operation — see block documentation.
        unsafe {
            lapic_write32(LAPIC_LVT_TIMER, LVT_TIMER_MASKED | LVT_TIMER_ONESHOT);
        }
    }

    // Reset all counters
    STRIKE_COUNT.store(0, Ordering::Release);
    MISSED_COUNT.store(0, Ordering::Release);
    LAST_PING_TSC.store(tsc::read_tsc(), Ordering::Release);
    WATCHDOG_ARMED.store(false, Ordering::Release);
    CONFIGURED_TIMEOUT_MS.store(0, Ordering::Release);
    CACHED_INITIAL_COUNT.store(0, Ordering::Release);
}

/// Pings the watchdog — called by the scheduler tick.
///
/// Resets the strike counter. If the watchdog is armed, the APIC timer
/// is reloaded with the cached initial count for the next period.
pub fn ping() {
    // Reset the strike counter
    STRIKE_COUNT.store(0, Ordering::Release);
    LAST_PING_TSC.store(tsc::read_tsc(), Ordering::Release);

    // If the watchdog is armed, reload the APIC timer
    if WATCHDOG_ARMED.load(Ordering::Acquire)
        && local_apic::lapic_timer_owner() == LapicTimerOwner::ExoNmiWatchdog
    {
        // Reload the one-shot timer (writing ICR restarts it)
        // SAFETY: validated low-level operation — see block documentation.
        unsafe {
            reload_timer();
        }
    }
}

/// Watchdog tick — called by the APIC timer ISR.
///
/// Increments the strike counter. If the threshold is reached,
/// triggers a HANDOFF to ExoPhoenix via the SSR.
///
/// ISR-SAFE: atomics only, no allocation, no blocking locks.
pub fn tick() {
    let strikes = STRIKE_COUNT.fetch_add(1, Ordering::AcqRel) + 1;
    MISSED_COUNT.fetch_add(1, Ordering::Relaxed);

    if strikes >= STRIKE_THRESHOLD {
        // ── HANDOFF to ExoPhoenix ──────────────────────────────────────
        // Log the event in ExoLedger (P0 zone)
        crate::security::exoledger::exo_ledger_append_p0(
            crate::security::exoledger::ActionTag::WatchdogExpired { strikes },
        );

        // Write HANDOFF_FLAG into the SSR — triggers Kernel A freeze
        // SAFETY: validated low-level operation — see block documentation.
        unsafe {
            crate::exophoenix::ssr::ssr_atomic(crate::exophoenix::ssr::SSR_HANDOFF_FLAG)
                .store(HANDOFF_FREEZE_REQ, Ordering::Release);
        }

        // Spin — the HANDOFF will freeze this core
        loop {
            core::hint::spin_loop();
        }
    }

    // Threshold not reached: reload the timer for the next period
    if WATCHDOG_ARMED.load(Ordering::Acquire)
        && local_apic::lapic_timer_owner() == LapicTimerOwner::ExoNmiWatchdog
    {
        // SAFETY: validated low-level operation — see block documentation.
        unsafe {
            reload_timer();
        }
    }
}

/// Checks the sealed IDT from the NMI path and requests ExoPhoenix handoff on
/// descriptor tampering.
///
/// NMI-safe: volatile IDT reads and atomics only.
pub fn exonmi_check_idt_integrity() {
    if crate::arch::x86_64::idt::idt_integrity_ok() {
        return;
    }

    // SAFETY: validated low-level operation — see block documentation.
    unsafe {
        crate::exophoenix::ssr::ssr_atomic(crate::exophoenix::ssr::SSR_HANDOFF_FLAG)
            .store(HANDOFF_FREEZE_REQ, Ordering::Release);
    }

    loop {
        core::hint::spin_loop();
    }
}

#[cfg(test)]
mod tests {
    use super::normalize_timeout_ms;

    #[test]
    fn test_normalize_timeout_ms_clamps_low_values() {
        assert_eq!(normalize_timeout_ms(1), 200);
    }

    #[test]
    fn test_normalize_timeout_ms_clamps_high_values() {
        assert_eq!(normalize_timeout_ms(u64::MAX), 30_000);
    }

    #[test]
    fn test_normalize_timeout_ms_preserves_in_range_values() {
        assert_eq!(normalize_timeout_ms(5_000), 5_000);
    }
}
