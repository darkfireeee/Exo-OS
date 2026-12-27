//! # arch/x86_64/acpi/pm_timer.rs — ACPI Power Management Timer
//!
//! The PM Timer is a 3.579545 MHz hardware timer accessible via I/O ports.
//! It is used as a last resort for TSC calibration when neither the PIT
//! nor the HPET are available (modern laptops, UEFI).
//!
//! ## Access
//! Via a 32-bit I/O port (PMTMR_BLK in the FADT, variable offset).
//! 24-bit or 32-bit counter depending on the chipset (bit 8 of FADT flags).

use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

static PM_TMR_PORT: AtomicU32 = AtomicU32::new(0);
static PM_TMR_32BIT: AtomicBool = AtomicBool::new(false);

// ── FADT Structure (minimal) ──────────────────────────────────────────────────

const FADT_HEADER_SIZE: usize = 36;
const FADT_PM_TMR_BLK_OFF: usize = FADT_HEADER_SIZE + 40; // offset 76 from start of FADT
const FADT_FLAGS_OFF: usize = FADT_HEADER_SIZE + 76; // offset 112
const FADT_TMR_VAL_EXT: u32 = 1 << 8;

// ── Initialization ───────────────────────────────────────────────────────────

/// Initializes the PM Timer.
///
/// Called by `init_acpi()` after locating the FACP/FADT table.
pub fn init_pm_timer(fadt_phys: u64) -> bool {
    use super::parser::acpi_read_unaligned;
    if fadt_phys == 0 {
        return false;
    };
    let Some(pm_tmr_blk) = acpi_read_unaligned::<u32>(fadt_phys + FADT_PM_TMR_BLK_OFF as u64)
    else {
        return false;
    };
    if pm_tmr_blk == 0 {
        return false;
    }

    let Some(fadt_flags) = acpi_read_unaligned::<u32>(fadt_phys + FADT_FLAGS_OFF as u64) else {
        return false;
    };

    PM_TMR_PORT.store(pm_tmr_blk, Ordering::Release);
    PM_TMR_32BIT.store((fadt_flags & FADT_TMR_VAL_EXT) != 0, Ordering::Release);
    true
}

// ── I/O Port (access from pm_timer) ───────────────────────────────────────────
// Small inline shim rather than calling super::super::x86_64::inl directly
