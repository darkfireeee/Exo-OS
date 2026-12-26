// kernel/src/memory/protection/smep.rs
//
// SMEP — Supervisor Mode Execution Prevention (Intel + AMD).
//
// The CPU refuses execution of code in user space (low canonical addresses)
// when CPL is 0 and CR4.SMEP = 1.
//
// References:
//   Intel SDM Vol.3A § 4.6.2 — "Supervisor-Mode Execution Prevention"
//   AMD APM Vol.2 § 5.16 — "Supervisor Mode Execution Prevention"
//
// Layer 0: no dependency on scheduler/process/ipc/fs.

use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

// ─────────────────────────────────────────────────────────────────────────────
// CR4 Bits
// ─────────────────────────────────────────────────────────────────────────────

/// CR4 bit 20 — SMEP.
pub const CR4_SMEP_BIT: u64 = 1 << 20;

// ─────────────────────────────────────────────────────────────────────────────
// SMEP Statistics
// ─────────────────────────────────────────────────────────────────────────────

#[repr(C)]
pub struct SmepStats {
    /// Number of SMEP activations.
    pub enable_count: AtomicU64,
    /// Number of temporary deactivations (legitimate, e.g. for user copy).
    pub disable_count: AtomicU64,
    /// Violations detected by fault handler.
    pub violation_count: AtomicU64,
    /// Redundant calls to `enable_smep` when already active.
    pub redundant_enable: AtomicU64,
}

impl SmepStats {
    const fn new() -> Self {
        Self {
            enable_count: AtomicU64::new(0),
            disable_count: AtomicU64::new(0),
            violation_count: AtomicU64::new(0),
            redundant_enable: AtomicU64::new(0),
        }
    }
}

unsafe impl Sync for SmepStats {}
pub static SMEP_STATS: SmepStats = SmepStats::new();

// ─────────────────────────────────────────────────────────────────────────────
// State
// ─────────────────────────────────────────────────────────────────────────────

static SMEP_ACTIVE: AtomicBool = AtomicBool::new(false);

// ─────────────────────────────────────────────────────────────────────────────
// Read / write CR4
// ─────────────────────────────────────────────────────────────────────────────

/// Reads CR4.
///
/// # Safety
/// CPL 0.
#[inline(always)]
unsafe fn read_cr4() -> u64 {
    crate::arch::x86_64::read_cr4()
}

/// Writes CR4.
///
/// # Safety
/// CPL 0. An incorrect value can make the system unstable.
#[inline(always)]
unsafe fn write_cr4(val: u64) {
    crate::arch::x86_64::write_cr4(val);
}

// ─────────────────────────────────────────────────────────────────────────────
// Public API
// ─────────────────────────────────────────────────────────────────────────────

/// Tests SMEP support via CPUID (leaf 7, subleaf 0, EBX bit 7).
#[inline]
pub fn smep_supported() -> bool {
    let (_, ebx, _, _) = crate::arch::x86_64::cpuid_ex(7, 0);
    ebx & (1 << 7) != 0
}

/// Enables SMEP on current CPU (CR4.SMEP = 1).
/// Idempotent.
///
/// # Safety
/// CPL 0.
pub unsafe fn enable_smep() {
    if !smep_supported() {
        return;
    }
    let cr4 = read_cr4();
    if cr4 & CR4_SMEP_BIT != 0 {
        SMEP_STATS.redundant_enable.fetch_add(1, Ordering::Relaxed);
        return;
    }
    write_cr4(cr4 | CR4_SMEP_BIT);
    SMEP_STATS.enable_count.fetch_add(1, Ordering::Relaxed);
    SMEP_ACTIVE.store(true, Ordering::Release);
}

/// SMEP subsystem initialization (called on BSP + each AP).
///
/// # Safety
/// CPL 0.
pub unsafe fn init() {
    enable_smep();
}
