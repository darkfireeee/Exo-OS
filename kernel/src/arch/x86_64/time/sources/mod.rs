// kernel/src/arch/x86_64/time/sources/mod.rs
//
// ════════════════════════════════════════════════════════════════════════════════
// Clock source registry — dynamic selection and monitoring
// ════════════════════════════════════════════════════════════════════════════════
//
// ## Available sources (in decreasing order of preference)
//
//   1. Invariant TSC (rating 400 / 350 with hypervisor)
//      Best resolution (CPU cycle), no HW access on each read.
//      Requires prior calibration and SMP synchronization.
//
//   2. 64-bit HPET (rating 320 / 300 if 32-bit)
//      Good precision (~14.318 MHz), UC MMIO without I/O overhead.
//      Reference source for TSC calibration.
//
//   3. ACPI PM Timer (rating 200)
//      Available on all ACPI PCs. Fixed frequency 3.579545 MHz.
//      Triple-read anti-glitch. Fallback if HPET is missing.
//
//   4. 8254 PIT (rating 50)
//      ISA legacy. Always present on x86. Only for last-resort.
//      May not work on QEMU TCG.
//
// ## Selection of the best source
//   `best_source_for_calibration()`: returns the most reliable available source
//   to calibrate the TSC (HPET > PM Timer > PIT > None).
//
//   `best_runtime_source()`: returns the source to use at runtime to
//   read current time (TSC > HPET > PM Timer > PIT).
//
// ## Health monitoring
//   Each source has a `SourceStatus`: Available, Degraded, Unavailable.
//   `source_health_check()` reads sources and compares values to
//   detect drift or failures.
//
// ## Rules
//   RULE TIME-04: Invariant TSC checked before use.
//   RULE TIME-08: HPET delta via wrapping_sub.
//   RULE PIT-QEMU-01: Unavailable PIT marked Degraded on QEMU TCG.
// ════════════════════════════════════════════════════════════════════════════════

use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

pub mod hpet;
pub mod pit;
pub mod pm_timer;
pub mod tsc;

// ── Trait ClockSource ─────────────────────────────────────────────────────────

/// Common trait for all hardware clock sources.
pub trait ClockSource {
    /// Selection priority: higher -> preferred source.
    fn rating(&self) -> u32;
    /// Indicates whether the source is available and functional.
    fn available(&self) -> bool;
}

// ── Source identifier ─────────────────────────────────────────────────────────

/// Enumerated identifier of clock sources.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceId {
    Tsc,
    Hpet,
    PmTimer,
    Pit,
    None,
}

// ── Source status ─────────────────────────────────────────────────────────────

/// Operational status of a clock source.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceStatus {
    /// Available and validated.
    Available,
    /// Available but with anomalies (drift, glitches).
    Degraded,
    /// Not available (missing hardware or failed init).
    Unavailable,
    /// Not yet tested.
    Untested,
}

// ── Source registry ───────────────────────────────────────────────────────────

/// Source registry entry.
#[derive(Debug, Clone, Copy)]
pub struct SourceEntry {
    pub id: SourceId,
    pub status: SourceStatus,
    pub rating: u32,
}

// Global registry of 4 sources.
const NUM_SOURCES: usize = 4;
static REGISTRY: [AtomicU32; NUM_SOURCES * 2] = [const { AtomicU32::new(0) }; NUM_SOURCES * 2];

/// Source index in REGISTRY.
const IDX_TSC: usize = 0;
const IDX_HPET: usize = 1;
const IDX_PMTIMER: usize = 2;
const IDX_PIT: usize = 3;

// Encoding: index*2 = status, index*2+1 = rating.
fn read_entry(idx: usize) -> SourceEntry {
    let ids = [
        SourceId::Tsc,
        SourceId::Hpet,
        SourceId::PmTimer,
        SourceId::Pit,
    ];
    let status_raw = REGISTRY[idx * 2].load(Ordering::Relaxed);
    let rating = REGISTRY[idx * 2 + 1].load(Ordering::Relaxed);
    let status = match status_raw {
        1 => SourceStatus::Available,
        2 => SourceStatus::Degraded,
        3 => SourceStatus::Unavailable,
        _ => SourceStatus::Untested,
    };
    SourceEntry {
        id: ids[idx],
        status,
        rating,
    }
}

fn write_entry(idx: usize, status: SourceStatus, rating: u32) {
    let status_raw: u32 = match status {
        SourceStatus::Available => 1,
        SourceStatus::Degraded => 2,
        SourceStatus::Unavailable => 3,
        SourceStatus::Untested => 0,
    };
    REGISTRY[idx * 2].store(status_raw, Ordering::Relaxed);
    REGISTRY[idx * 2 + 1].store(rating, Ordering::Relaxed);
}

// ── Registry initialization ───────────────────────────────────────────────────

static REGISTRY_INIT_DONE: AtomicBool = AtomicBool::new(false);

/// Initializes and probes all available sources.
/// To be called from `time_init()` after ACPI and TSC initialization.
pub fn init_sources() {
    if REGISTRY_INIT_DONE.swap(true, Ordering::Relaxed) {
        return;
    }

    // TSC: always present; invariant determines rating.
    tsc::init_tsc_source();
    let tsc_rating = tsc::tsc_rating();
    write_entry(IDX_TSC, SourceStatus::Available, tsc_rating);

    // HPET: available if `hpet_available()`.
    hpet::init_hpet_source();
    if hpet::available() {
        let r = if hpet::HpetSource.available() {
            hpet::HpetSource.rating()
        } else {
            0
        };
        write_entry(IDX_HPET, SourceStatus::Available, r);
    } else {
        write_entry(IDX_HPET, SourceStatus::Unavailable, 0);
    }

    // PM Timer: available if port is non-zero.
    if pm_timer::available() || pm_timer::auto_detect() {
        write_entry(IDX_PMTIMER, SourceStatus::Available, 200);
    } else {
        write_entry(IDX_PMTIMER, SourceStatus::Unavailable, 0);
    }

    // PIT: always present in theory, but tested first.
    let pit_status = if pit::qemu_tcg_detected() {
        SourceStatus::Degraded
    } else {
        SourceStatus::Available
    };
    write_entry(IDX_PIT, pit_status, pit::PitSource.rating());
}

// ── Health monitoring ─────────────────────────────────────────────────────────

/// Updates rating of a source (e.g., upgrade TSC after successful calibration).
pub fn update_source_rating(id: SourceId, rating: u32) {
    let idx = match id {
        SourceId::Tsc => IDX_TSC,
        SourceId::Hpet => IDX_HPET,
        SourceId::PmTimer => IDX_PMTIMER,
        SourceId::Pit => IDX_PIT,
        SourceId::None => return,
    };
    let current_status = read_entry(idx).status;
    write_entry(idx, current_status, rating);
}
