// kernel/src/memory/core/address.rs
//
// Address translations, alignment assertions, utilities.
// Layer 0 — no external dependencies.

use super::constants::{HUGE_PAGE_SIZE, PAGE_SIZE};
use super::layout::{
    kernel_slide, KERNEL_IMAGE_MAX_SIZE, PHYS_MAP_BASE, PHYS_MAP_SIZE};

use super::types::{PhysAddr, VirtAddr};

// ─────────────────────────────────────────────────────────────────────────────
// PHYSICAL ↔ VIRTUAL TRANSLATIONS (via the kernel physmap region)
// ─────────────────────────────────────────────────────────────────────────────

/// Translates a physical address to a virtual address via direct physmap.
///
/// The physmap maps the entirety of physical RAM to PHYS_MAP_BASE as
/// read/write (kernel mode only). Always valid during kernel execution
/// after init_phys_map().
///
/// # Panics
/// In debug mode, panics if the address exceeds PHYS_MAP_SIZE.
#[inline(always)]
pub fn phys_to_virt(phys: PhysAddr) -> VirtAddr {
    debug_assert!(
        phys.as_u64() < PHYS_MAP_SIZE as u64,
        "phys_to_virt: adresse physique 0x{:016x} dépasse la physmap (max 0x{:016x})",
        phys.as_u64(),
        PHYS_MAP_SIZE
    );
    // SAFETY: physmap initialized at boot; offset in the canonical kernel space.
    unsafe { VirtAddr::new_unchecked(PHYS_MAP_BASE.as_u64() + phys.as_u64()) }
}

/// Translates a physmap virtual address to a physical address.
///
/// # Panics
/// In debug mode, panics if the address is outside the physmap.
#[inline(always)]
pub fn virt_to_phys_physmap(virt: VirtAddr) -> PhysAddr {
    debug_assert!(
        virt >= PHYS_MAP_BASE && virt.as_u64() < PHYS_MAP_BASE.as_u64() + PHYS_MAP_SIZE as u64,
        "virt_to_phys_physmap: adresse 0x{:016x} hors physmap",
        virt.as_u64()
    );
    PhysAddr::new(virt.as_u64() - PHYS_MAP_BASE.as_u64())
}

/// Physical address of something in the kernel image: code, constant or static.
#[inline(always)]
pub fn kernel_virt_to_phys(virt: VirtAddr) -> PhysAddr {
    debug_assert!(
        virt.as_u64().wrapping_sub(kernel_slide()) < KERNEL_IMAGE_MAX_SIZE as u64 || cfg!(not(target_os = "none")),
        "kernel_virt_to_phys: 0x{:016x} is not in the image",
        virt.as_u64()
    );
    PhysAddr::new(virt.as_u64() - kernel_slide())
}

// ─────────────────────────────────────────────────────────────────────────────
// ALIGNMENT CHECKS
// ─────────────────────────────────────────────────────────────────────────────

/// Checks that `size` is non-zero and a power of 2.
#[inline(always)]
pub const fn is_power_of_two(size: usize) -> bool {
    size != 0 && (size & (size - 1)) == 0
}

/// Rounds `value` down to a multiple of `align`.
/// `align` must be a power of 2.
#[inline(always)]
pub const fn align_down(value: usize, align: usize) -> usize {
    debug_assert!(is_power_of_two(align));
    value & !(align - 1)
}

/// Rounds `value` up to a multiple of `align`.
/// `align` must be a power of 2.
#[inline(always)]
pub const fn align_up(value: usize, align: usize) -> usize {
    debug_assert!(is_power_of_two(align));
    (value + align - 1) & !(align - 1)
}

/// Checks if `value` is aligned to `align`.
#[inline(always)]
pub const fn is_aligned(value: usize, align: usize) -> bool {
    (value & (align - 1)) == 0
}

// ─────────────────────────────────────────────────────────────────────────────
// x86_64 CANONICALIZATION
// ─────────────────────────────────────────────────────────────────────────────

/// Canonicalizes a 64-bit virtual address (sign-extension bit 47).
/// Required before any loading into CR3 or page table access.
#[inline(always)]
pub const fn canonicalize(addr: u64) -> u64 {
    // Shift left 16, then arithmetic shift right 16 = sign-extend bit 47
    (((addr << 16) as i64) >> 16) as u64
}

/// Checks if an address is canonical according to x86_64 rules.
/// Non-canonical addresses trigger a #GP fault.
#[inline(always)]
pub const fn is_canonical(addr: u64) -> bool {
    let extended = canonicalize(addr);
    extended == addr
}

/// Checks if a pointer is usable as a canonical user address.
#[inline(always)]
pub const fn is_user_canonical(addr: u64) -> bool {
    is_canonical(addr) && addr < 0x0000_8000_0000_0000
}

// ─────────────────────────────────────────────────────────────────────────────
// STATIC CHECKS
// ─────────────────────────────────────────────────────────────────────────────

const _: () = assert!(
    is_power_of_two(PAGE_SIZE),
    "PAGE_SIZE doit être puissance de 2"
);
const _: () = assert!(
    is_power_of_two(HUGE_PAGE_SIZE),
    "HUGE_PAGE_SIZE doit être puissance de 2"
);
const _: () = assert!(PAGE_SIZE == 4096, "PAGE_SIZE doit être 4096 pour x86_64");
const _: () = assert!(HUGE_PAGE_SIZE == 2097152, "HUGE_PAGE_SIZE doit être 2MiB");
const _: () = assert!(
    align_up(0, PAGE_SIZE) == 0,
    "align_up(0, PAGE_SIZE) doit être 0"
);
const _: () = assert!(
    align_up(1, PAGE_SIZE) == PAGE_SIZE,
    "align_up(1, PAGE_SIZE) doit être PAGE_SIZE"
);
const _: () = assert!(
    align_down(PAGE_SIZE + 1, PAGE_SIZE) == PAGE_SIZE,
    "align_down doit arrondir vers le bas"
);
