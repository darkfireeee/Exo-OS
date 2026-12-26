// kernel/src/memory/protection/pku.rs
//
// PKU — Protection Keys for Userspace (Intel MPX successor).
//
// The PKRU register (32 bits) associates 2 bits with each key (0..15):
//   bit[2k]   = AD (Access Disable)   — disables read + write
//   bit[2k+1] = WD (Write Disable)    — disables write only
//
// Pages carry a "pkey" (4 bits) in their PTEs (bits 62:59).
// CR4.PKE = 1 enables the mechanism in user-mode.
// CR4.PKS = 1 enables the mechanism in kernel-mode (new Intel feature).
//
// References:
//   Intel SDM Vol.3A § 4.6.2 — "Protection Keys"
//   AMD APM Vol.2 § 5.20 — "Page-Based Protection Keys"
//
// Layer 0 — no scheduler/process/ipc/fs dependencies.

use core::sync::atomic::{AtomicU64, Ordering};

// ─────────────────────────────────────────────────────────────────────────────
// Constants
// ─────────────────────────────────────────────────────────────────────────────

/// CR4 bit 22 — PKE (Protection Keys Enable, user).
pub const CR4_PKE_BIT: u64 = 1 << 22;

/// Bit AD in PKRU for key `k`: bit 2k.
#[inline(always)]
pub const fn pkru_ad_bit(k: u8) -> u32 {
    1u32 << (k as u32 * 2)
}

/// Bit WD in PKRU for key `k`: bit 2k+1.
#[inline(always)]
pub const fn pkru_wd_bit(k: u8) -> u32 {
    1u32 << (k as u32 * 2 + 1)
}

// ─────────────────────────────────────────────────────────────────────────────
/// Key 2 reserved for guard pages (inaccessible).
pub const PKU_GUARD_KEY: u8 = 2;
/// Key 3 reserved for MMIO data.
pub const PKU_MMIO_KEY: u8 = 3;
// Keys 4..15 free for dynamic allocation by userland / driver.

// ─────────────────────────────────────────────────────────────────────────────
// Statistics
// ─────────────────────────────────────────────────────────────────────────────

#[repr(C)]
pub struct PkuStats {
    pub enable_count: AtomicU64,
    pub alloc_count: AtomicU64,
    pub free_count: AtomicU64,
    pub pkru_write_count: AtomicU64,
    pub violation_count: AtomicU64,
    pub exhausted_count: AtomicU64,
}

impl Default for PkuStats {
    fn default() -> Self {
        Self::new()
    }
}

impl PkuStats {
    const fn new() -> Self {
        Self {
            enable_count: AtomicU64::new(0),
            alloc_count: AtomicU64::new(0),
            free_count: AtomicU64::new(0),
            pkru_write_count: AtomicU64::new(0),
            violation_count: AtomicU64::new(0),
            exhausted_count: AtomicU64::new(0),
        }
    }
}

unsafe impl Sync for PkuStats {}
pub static PKU_STATS: PkuStats = PkuStats::new();

// ─────────────────────────────────────────────────────────────────────────────
// Read / write PKRU via XSAVE instructions
// ─────────────────────────────────────────────────────────────────────────────

/// Writes `val` into the PKRU register.
///
/// # Safety
/// CPL 0 or user (RDPKRU user-mode ok if CR4.PKE).
#[inline(always)]
pub unsafe fn wrpkru(val: u32) {
    crate::arch::x86_64::wrpkru_raw(val);
    PKU_STATS.pkru_write_count.fetch_add(1, Ordering::Relaxed);
}

// ─────────────────────────────────────────────────────────────────────────────
// CR4 read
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

/// PKU supported: CPUID.7.0:ECX bit 3.
#[inline]
pub fn pku_supported() -> bool {
    let (_, _, ecx, _) = crate::arch::x86_64::cpuid_ex(7, 0);
    ecx & (1 << 3) != 0
}

// ─────────────────────────────────────────────────────────────────────────────
// PKU enable
// ─────────────────────────────────────────────────────────────────────────────

/// Enables PKU (CR4.PKE = 1) and configures initial PKRU.
///
/// Initial config:
///   - Key 0 (default) : AD=0 WD=0 -> accessible in R/W.
///   - Key 1 (heap)    : AD=0 WD=0 -> accessible R/W (managed by key hypervisor).
///   - Key 2 (guard)   : AD=1 WD=0 -> inaccessible.
///   - Key 3 (MMIO)    : AD=0 WD=1 -> read-only (MMIO data protection).
///   - Keys 4..15      : AD=0 WD=0 -> accessible (allocated dynamically).
///
/// # Safety
/// CPL 0.
pub unsafe fn enable_pku() {
    if !pku_supported() {
        return;
    }
    let cr4 = read_cr4();
    write_cr4(cr4 | CR4_PKE_BIT);
    PKU_STATS.enable_count.fetch_add(1, Ordering::Relaxed);

    // Initial PKRU: key 2 (guard) inaccessible.
    let pkru: u32 = pkru_ad_bit(PKU_GUARD_KEY) // key 2 AD
                  | pkru_wd_bit(PKU_MMIO_KEY); // key 3 WD
    wrpkru(pkru);
}

// ─────────────────────────────────────────────────────────────────────────────
// Initialization
// ─────────────────────────────────────────────────────────────────────────────

/// Initializes PKU. Must be called on BSP + each AP after page tables initialization.
///
/// # Safety
/// CPL 0.
pub unsafe fn init() {
    enable_pku();
}
