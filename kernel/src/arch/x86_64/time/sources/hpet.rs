// kernel/src/arch/x86_64/time/sources/hpet.rs
//
// ════════════════════════════════════════════════════════════════════════════════
// HPET source — capabilities, counter width, overflow guard, safe delta
// ════════════════════════════════════════════════════════════════════════════════
//
// ## HPET Architecture (High Precision Event Timer)
//   Intel IA-PC HPET Architecture Specification 1.0a
//   MMIO base: read from the ACPI HPET table (signature "HPET"), base_address.
//
//   Registers (offset from Base):
//     0x000 : General Capabilities and ID Register (64-bit, RO)
//       [63:32] clock period in femtoseconds (COUNTER_CLK_PERIOD)
//       [31:16] Vendor ID
//       [12]    3-bit rev (bits 12..8 = REV_ID)
//       [13]    COUNT_SIZE_CAP: 1 = 64-bit counter, 0 = 32-bit counter
//       [7..5]  NUM_TIM_CAP: number of timers - 1
//       [0]     REV_ID (bits 7:0)
//     0x010 : General Configuration Register (64-bit, RW)
//       bit 0  = ENABLE_CNF (1 = counter active)
//       bit 1  = LEG_RT_CNF (Legacy Routing Config)
//     0x020 : General Interrupt Status Register (64-bit, RW)
//     0x0F0 : Main Counter Value Register (64-bit, RO — read twice if 32-bit)
//     0x100 : Timer N Configuration Register (timers 0..31)
//
// ## Counter width (RULE TIME-08)
//   COUNT_SIZE_CAP=1 -> 64-bit: rollover every ~42 billion years.
//   COUNT_SIZE_CAP=0 -> 32-bit: rollover every 2^32 / freq ≈ 300 seconds
//     at 14.318 MHz (PIT-compatible HPET frequency).
//   -> Use wrapping_sub() systematically for both cases.
//   -> For 32-bit, detect an overflow (bit_64 XOR bit_32 read) and increment
//     a wrap counter.
//
// ## Minimum Delta (Intel HPET spec §2.2)
//   Comparison value for one-shot timers must be at least
//   MIN_DELTA_TICKS > current counter + minimum_delta.
//   Typically >= 100 HPET ticks (≈ 7 µs at 14.318 MHz).
// ════════════════════════════════════════════════════════════════════════════════

use super::ClockSource;
use crate::arch::x86_64::acpi::hpet as hpet_acpi;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

// ── HPET register offsets ─────────────────────────────────────────────────────

const HPET_REG_CAP_ID: u64 = 0x000; // Capabilities and ID (RO)
const HPET_REG_COUNTER: u64 = 0x0F0; // Main Counter Value (RO)

// ── CAP_ID register bits ──────────────────────────────────────────────────────

const CAP_COUNT_SIZE_CAP: u64 = 1 << 13; // 1 = 64-bit counter
const CAP_CLK_PERIOD_SHIFT: u32 = 32; // bits 63:32 = clock period femtos

// ── Constants ─────────────────────────────────────────────────────────────────

/// Femtoseconds per second.
const FEMTOS_PER_SEC: u64 = 1_000_000_000_000_000;

// ── HPET globals ──────────────────────────────────────────────────────────────

static HPET_IS_64BIT: AtomicBool = AtomicBool::new(false);
static HPET_FREQ_HZ: AtomicU64 = AtomicU64::new(0);
static HPET_BASE_ADDR: AtomicU64 = AtomicU64::new(0);
/// 32-bit overflow counter (incremented on each detected rollover).
static HPET_OVF_COUNT: AtomicU64 = AtomicU64::new(0);
/// Last observed 32-bit value (for rollover detection).
static HPET_LAST_32: AtomicU32 = AtomicU32::new(0);
static HPET_INIT_DONE: AtomicBool = AtomicBool::new(false);

// ── Initialization ────────────────────────────────────────────────────────────

/// Initializes HPET capabilities from MMIO registers.
/// To be called once from `time_init()`, after `acpi::hpet::init()`.
pub fn init_hpet_source() {
    if HPET_INIT_DONE.swap(true, Ordering::Relaxed) {
        return;
    }

    let base = hpet_acpi::hpet_virt_base();
    if base == 0 {
        return;
    } // HPET not available.

    HPET_BASE_ADDR.store(base, Ordering::Relaxed);

    // Read CAP_ID to extract period and counter width.
    let cap = mmio_read64(base + HPET_REG_CAP_ID);
    let period_femtos = cap >> CAP_CLK_PERIOD_SHIFT;
    let is_64bit = (cap & CAP_COUNT_SIZE_CAP) != 0;

    let freq_hz = FEMTOS_PER_SEC.checked_div(period_femtos).unwrap_or(0);

    HPET_IS_64BIT.store(is_64bit, Ordering::Relaxed);
    HPET_FREQ_HZ.store(freq_hz, Ordering::Relaxed);

    // Initialize LAST_32 with the current value.
    if !is_64bit {
        let initial = mmio_read64(base + HPET_REG_COUNTER) as u32;
        HPET_LAST_32.store(initial, Ordering::Relaxed);
    }
}

// ── HPET ClockSource source ───────────────────────────────────────────────────

pub struct HpetSource;

impl ClockSource for HpetSource {
    fn rating(&self) -> u32 {
        if HPET_IS_64BIT.load(Ordering::Relaxed) {
            320
        } else {
            300
        }
    }

    fn available(&self) -> bool {
        hpet_acpi::hpet_available()
    }
}

// ── Counter reading ───────────────────────────────────────────────────────────

/// Reads current HPET counter.
///
/// For 32-bit HPET: detects overflows and returns an extended 64-bit counter.
/// For 64-bit HPET: direct read.
/// RULE TIME-08: always wrapping_sub for deltas.
#[inline]
pub fn read_counter_extended() -> u64 {
    let base = HPET_BASE_ADDR.load(Ordering::Relaxed);
    if base == 0 {
        return hpet_acpi::hpet_read_counter();
    }

    if HPET_IS_64BIT.load(Ordering::Relaxed) {
        // 64-bit: direct read, no overflow possible.
        mmio_read64(base + HPET_REG_COUNTER)
    } else {
        // 32-bit: detect rollover.
        read_32bit_extended(base)
    }
}

/// 32-bit read with overflow handling.
/// Increments HPET_OVF_COUNT on each rollover and returns an extended 64-bit counter.
fn read_32bit_extended(base: u64) -> u64 {
    let raw = mmio_read64(base + HPET_REG_COUNTER) as u32;
    let prev = HPET_LAST_32.load(Ordering::Relaxed);

    // Rollover detected: raw < prev (the counter wrapped).
    if raw < prev {
        HPET_OVF_COUNT.fetch_add(1, Ordering::Relaxed);
    }
    HPET_LAST_32.store(raw, Ordering::Relaxed);

    let ovf = HPET_OVF_COUNT.load(Ordering::Relaxed);
    // Reconstruct 64-bit counter: (overflows << 32) | raw.
    (ovf << 32) | raw as u64
}

// ── Exposed primitives ────────────────────────────────────────────────────────

/// Reads current HPET counter (wrapper for public API).
#[inline(always)]
pub fn read() -> u64 {
    read_counter_extended()
}

/// HPET frequency in Hz.
#[inline(always)]
pub fn freq_hz() -> u64 {
    let hz = HPET_FREQ_HZ.load(Ordering::Relaxed);
    if hz > 0 {
        hz
    } else {
        hpet_acpi::hpet_freq_hz()
    }
}

/// `true` if HPET is active and initialized.
#[inline(always)]
pub fn available() -> bool {
    hpet_acpi::hpet_available()
}

// ── MMIO primitives ───────────────────────────────────────────────────────────

/// 64-bit non-cacheable MMIO read (volatile read).
#[inline(always)]
fn mmio_read64(addr: u64) -> u64 {
    // SAFETY: addr is a valid HPET MMIO address, Uncacheable.
    unsafe { (addr as *const u64).read_volatile() }
}
