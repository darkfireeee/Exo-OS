// kernel/src/memory/protection/smap.rs
//
// SMAP — Supervisor Mode Access Prevention.
//
// When CR4.SMAP = 1, any *data* access in user space by the kernel
// generates a #PF — unless the kernel has previously executed `STAC` (set AC).
// `CLAC` (clear AC) closes this window.
//
// References:
//   Intel SDM Vol.3A § 4.6.3 — "Supervisor-Mode Access Prevention"
//   AMD APM Vol.2 § 5.17 — "Supervisor Mode Access Prevention"
//
// Layer 0: no scheduler/process/ipc/fs dependencies.

use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

// ─────────────────────────────────────────────────────────────────────────────
// CR4 / EFLAGS.AC bits
// ─────────────────────────────────────────────────────────────────────────────

/// CR4 bit 21 — SMAP.
pub const CR4_SMAP_BIT: u64 = 1 << 21;

// ─────────────────────────────────────────────────────────────────────────────
// Statistics
// ─────────────────────────────────────────────────────────────────────────────

#[repr(C)]
pub struct SmapStats {
    pub enable_count: AtomicU64,
    pub disable_count: AtomicU64,
    pub stac_count: AtomicU64,
    pub clac_count: AtomicU64,
    pub violation_count: AtomicU64,
    pub redundant_enable: AtomicU64,
}

impl Default for SmapStats {
    fn default() -> Self {
        Self::new()
    }
}

impl SmapStats {
    const fn new() -> Self {
        Self {
            enable_count: AtomicU64::new(0),
            disable_count: AtomicU64::new(0),
            stac_count: AtomicU64::new(0),
            clac_count: AtomicU64::new(0),
            violation_count: AtomicU64::new(0),
            redundant_enable: AtomicU64::new(0),
        }
    }
}

unsafe impl Sync for SmapStats {}
pub static SMAP_STATS: SmapStats = SmapStats::new();

static SMAP_ACTIVE: AtomicBool = AtomicBool::new(false);

// ─────────────────────────────────────────────────────────────────────────────
// CR4 helpers
// ─────────────────────────────────────────────────────────────────────────────

/// # Safety: CPL 0.
#[inline(always)]
unsafe fn read_cr4() -> u64 {
    crate::arch::x86_64::read_cr4()
}

/// # Safety: CPL 0.
#[inline(always)]
unsafe fn write_cr4(val: u64) {
    crate::arch::x86_64::write_cr4(val);
}

// ─────────────────────────────────────────────────────────────────────────────
// CPUID detection
// ─────────────────────────────────────────────────────────────────────────────

/// Tests SMAP support: CPUID leaf 7, subleaf 0, EBX bit 20.
#[inline]
pub fn smap_supported() -> bool {
    let (_, ebx, _, _) = crate::arch::x86_64::cpuid_ex(7, 0);
    ebx & (1 << 20) != 0
}

// ─────────────────────────────────────────────────────────────────────────────
// Inline STAC / CLAC
// ─────────────────────────────────────────────────────────────────────────────

/// `STAC` — opens the SMAP access window (RFLAGS.AC = 1).
/// To be used right before copy_from_user / copy_to_user.
///
/// # Safety
/// CPL 0. The window must be closed by `clac()` as early as possible.
#[inline(always)]
pub unsafe fn stac() {
    if !SMAP_ACTIVE.load(Ordering::Acquire) {
        return;
    }
    crate::arch::x86_64::stac_raw();
    SMAP_STATS.stac_count.fetch_add(1, Ordering::Relaxed);
}

/// `CLAC` — closes the SMAP access window (RFLAGS.AC = 0).
///
/// # Safety
/// CPL 0.
#[inline(always)]
pub unsafe fn clac() {
    if !SMAP_ACTIVE.load(Ordering::Acquire) {
        return;
    }
    crate::arch::x86_64::clac_raw();
    SMAP_STATS.clac_count.fetch_add(1, Ordering::Relaxed);
}

// ─────────────────────────────────────────────────────────────────────────────
// SMAP enable / disable
// ─────────────────────────────────────────────────────────────────────────────

/// Enables SMAP on the current CPU.
///
/// # Safety
/// CPL 0, interruptible safe.
pub unsafe fn enable_smap() {
    if !smap_supported() {
        return;
    }
    let cr4 = read_cr4();
    if cr4 & CR4_SMAP_BIT != 0 {
        SMAP_ACTIVE.store(true, Ordering::Release);
        SMAP_STATS.redundant_enable.fetch_add(1, Ordering::Relaxed);
        return;
    }
    // Ensure AC = 0 before enabling SMAP to avoid opening a window.
    crate::arch::x86_64::clac_raw();
    write_cr4(cr4 | CR4_SMAP_BIT);
    SMAP_STATS.enable_count.fetch_add(1, Ordering::Relaxed);
    SMAP_ACTIVE.store(true, Ordering::Release);
}

// ─────────────────────────────────────────────────────────────────────────────
// Initialization
// ─────────────────────────────────────────────────────────────────────────────

/// Initializes SMAP: must be called on BSP + each AP.
///
/// # Safety
/// CPL 0.
pub unsafe fn init() {
    enable_smap();
}
