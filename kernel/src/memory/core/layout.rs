// kernel/src/memory/core/layout.rs
//
// Static memory map of the Exo-OS kernel — x86_64.
// All constants represent virtual addresses in the
// kernel address space (above 0xFFFF_8000_0000_0000).
// Layer 0 — no external dependencies.

use core::sync::atomic::{AtomicU64, Ordering};

use super::constants::{GIGA_PAGE_SIZE, PAGE_SIZE};
use super::types::VirtAddr;

// ─────────────────────────────────────────────────────────────────────────────
// PHYSMAP — direct mapping of all physical RAM into kernel
// ─────────────────────────────────────────────────────────────────────────────

/// Physmap base: start of kernel region.
/// All physical RAM is accessible at PHYS_MAP_BASE + phys_addr.
pub const PHYS_MAP_BASE: VirtAddr = VirtAddr::new(0xFFFF_8000_0000_0000);

/// Physmap size (64 TiB — covers largest NUMA systems).
pub const PHYS_MAP_SIZE: usize = 64 * 1024 * 1024 * 1024 * 1024; // 64 TiB

/// Initial coverage guaranteed by boot tables prior to extension.
pub const PHYSMAP_INITIAL_COVERAGE: usize = GIGA_PAGE_SIZE; // 1 GiB

#[link_section = ".data.settled"]
static PHYSMAP_LIMIT: AtomicU64 = AtomicU64::new(PHYSMAP_INITIAL_COVERAGE as u64);

/// End of physmap (exclusive).
pub const PHYS_MAP_END: VirtAddr = VirtAddr::new(0xFFFF_C000_0000_0000);

#[inline]
pub fn physmap_limit() -> u64 {
    PHYSMAP_LIMIT.load(Ordering::Acquire)
}

#[inline]
pub fn set_physmap_limit(limit: u64) {
    let capped = limit.min(PHYS_MAP_SIZE as u64);
    let mut current = PHYSMAP_LIMIT.load(Ordering::Acquire);
    while capped > current {
        match PHYSMAP_LIMIT.compare_exchange(current, capped, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => return,
            Err(actual) => current = actual,
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// VMALLOC — virtually contiguous allocations (physically non-contiguous)
// ─────────────────────────────────────────────────────────────────────────────

/// Base of vmalloc region.
pub const VMALLOC_BASE: VirtAddr = VirtAddr::new(0xFFFF_C000_0000_0000);

/// End of vmalloc region (exclusive).
pub const VMALLOC_END: VirtAddr = VirtAddr::new(0xFFFF_E000_0000_0000);

// ─────────────────────────────────────────────────────────────────────────────
// MODULES / PLATFORM — space for drivers and dynamic modules
// ─────────────────────────────────────────────────────────────────────────────

/// Base for modules/drivers (after vmalloc).
pub const MODULES_BASE: VirtAddr = VirtAddr::new(0xFFFF_E000_0000_0000);

/// End of modules region (exclusive).
pub const MODULES_END: VirtAddr = VirtAddr::new(0xFFFF_E800_0000_0000);

// ─────────────────────────────────────────────────────────────────────────────
// FIXMAP — permanent mappings at fixed addresses (APIC, ACPI...)
// ─────────────────────────────────────────────────────────────────────────────

/// Base of fixmap region.
pub const FIXMAP_BASE: VirtAddr = VirtAddr::new(0xFFFF_E800_0000_0000);

/// End of fixmap (exclusive).
pub const FIXMAP_END: VirtAddr = VirtAddr::new(0xFFFF_F000_0000_0000);

// ─────────────────────────────────────────────────────────────────────────────
// KERNEL HEAP — dynamic kernel allocations (kmalloc/vmalloc)
// ─────────────────────────────────────────────────────────────────────────────

/// Base of dynamic kernel heap.
pub const KERNEL_HEAP_START: VirtAddr = VirtAddr::new(0xFFFF_F000_0000_0000);

// ─────────────────────────────────────────────────────────────────────────────
// IPC RING MAP — shared kernel↔user IPC buffers
// ─────────────────────────────────────────────────────────────────────────────

/// End of IPC ring region (exclusive).
pub const IPC_RING_MAP_END: VirtAddr = VirtAddr::new(0xFFFF_F200_0000_0000);

// ─────────────────────────────────────────────────────────────────────────────
// DMA MAP — coherent mapped DMA buffers (UC or WC depending on type)
// ─────────────────────────────────────────────────────────────────────────────

/// Base of coherent DMA map region.
pub const DMA_MAP_BASE: VirtAddr = VirtAddr::new(0xFFFF_F200_0000_0000);

/// End of DMA map region (exclusive).
pub const DMA_MAP_END: VirtAddr = VirtAddr::new(0xFFFF_F300_0000_0000);

// ─────────────────────────────────────────────────────────────────────────────
// KERNEL IMAGE — text, data, BSS, rodata of linked ELF kernel
// ─────────────────────────────────────────────────────────────────────────────

/// The kernel image is somewhere in this region: the last entry of the first level of the page tables.
/// `arch/x86_64/boot/high_half.rs` draws its place at each start.
pub const KERNEL_REGION_START: VirtAddr = VirtAddr::new(0xFFFF_FF80_0000_0000);

/// Size of the region of the kernel image (512 GiB).
pub const KERNEL_REGION_SIZE: u64 = 1 << 39;

/// The image, with its `.bss`, ends below this physical address: the linker script checks it.
pub const KERNEL_IMAGE_MAX_SIZE: usize = 128 * 1024 * 1024;

/// Physical address where the boot loader puts the kernel image, and where it is linked.
pub const KERNEL_LOAD_PHYS_ADDR: u64 = 0x0010_0000; // 1 MiB

/// What the image has moved by: a physical address in the image, plus the slide, is where it is seen.
/// 0 before the move, and in unit tests.
#[link_section = ".data.settled"]
static KERNEL_SLIDE: AtomicU64 = AtomicU64::new(0);

/// See [`KERNEL_SLIDE`]. Not for anything that a program can read: it is a secret.
#[inline]
pub fn kernel_slide() -> u64 {
    KERNEL_SLIDE.load(Ordering::Relaxed)
}

/// Called once, by the code that moves the kernel.
pub fn set_kernel_slide(slide: u64) {
    KERNEL_SLIDE.store(slide, Ordering::Relaxed);
}

// ─────────────────────────────────────────────────────────────────────────────
// USER SPACE — limits of user address space
// ─────────────────────────────────────────────────────────────────────────────

/// First valid address in user space (avoids null page).
pub const USER_START: VirtAddr = VirtAddr::new(0x0000_0000_0001_0000);

/// First invalid address after canonical user space.
/// SAFETY: This value is NOT canonical (bit 47 = 1 -> sign-extend towards kernel),
/// therefore we must use new_unchecked to preserve the raw value.
pub const USER_END: VirtAddr = unsafe { VirtAddr::new_unchecked(0x0000_8000_0000_0000) };

/// User stack: the highest place that its top may have (see `loader.rs`, that draws it).
pub const USER_STACK_TOP: VirtAddr = VirtAddr::new(0x0000_7FFF_FFFF_0000);

/// Maximum user stack size (8 MiB by default, configurable via setrlimit).
pub const USER_STACK_DEFAULT_SIZE: usize = 8 * 1024 * 1024; // 8 MiB

/// Initial stack physically mapped at startup of an ELF image.
///
/// The rlimit remains `USER_STACK_DEFAULT_SIZE`; these pages are only
/// the minimal eager bootstrap prior to demand-paged growth.
pub const USER_STACK_BOOTSTRAP_PAGES: usize = 8;
pub const USER_STACK_BOOTSTRAP_SIZE: usize = USER_STACK_BOOTSTRAP_PAGES * PAGE_SIZE;

// ─────────────────────────────────────────────────────────────────────────────
// FIXMAP SLOTS — predefined indices in fixmap region
// ─────────────────────────────────────────────────────────────────────────────

/// Fixmap index for local LAPIC.
pub const FIXMAP_LAPIC: usize = 0;

/// Fixmap index for HPET.
pub const FIXMAP_HPET: usize = 4;

/// Fixmap base index for Intel VT-d DRHD MMIO pages (slots 6..14, up to 8 units).
pub const FIXMAP_VTD_BASE: usize = 6;

/// Fixmap index for QEMU `edu` PCI DMA device BAR0 MMIO (used by F7 fault qualification).
pub const FIXMAP_EDU_MMIO: usize = 14;

/// Fixmap index for primary NIC MMIO BAR (used by F7 adversarial NIC DMAR qualification).
pub const FIXMAP_NIC_MMIO: usize = 15;

/// Fixmap index for secondary NIC MMIO page (e.g., VirtIO-Net notify capability page).
pub const FIXMAP_NIC_MMIO_AUX: usize = 16;

/// Fixmap index of the first I/O APIC, and how many there can be.
pub const FIXMAP_IOAPIC_BASE: usize = 18;
pub const FIXMAP_IOAPIC_COUNT: usize = 8;

/// Returns virtual address of a fixmap slot by its index.
#[inline(always)]
pub const fn fixmap_slot_addr(idx: usize) -> VirtAddr {
    // Slots are at FIXMAP_BASE + idx * PAGE_SIZE from the end (growing downwards)
    // Convention: fixmaps are addressed from the END of the region downwards
    VirtAddr::new(FIXMAP_END.as_u64() - (idx as u64 + 1) * PAGE_SIZE as u64)
}

// ─────────────────────────────────────────────────────────────────────────────
// STATIC LAYOUT CONSISTENCY CHECKS
// ─────────────────────────────────────────────────────────────────────────────

const _: () = assert!(
    PHYS_MAP_BASE.as_u64() >= 0xFFFF_8000_0000_0000,
    "PHYS_MAP_BASE doit être dans l'espace noyau"
);
const _: () = assert!(
    VMALLOC_BASE.as_u64() >= PHYS_MAP_END.as_u64(),
    "VMALLOC_BASE doit suivre la physmap"
);
const _: () = assert!(
    MODULES_BASE.as_u64() >= VMALLOC_END.as_u64(),
    "MODULES_BASE doit suivre vmalloc"
);
const _: () = assert!(
    FIXMAP_BASE.as_u64() >= MODULES_END.as_u64(),
    "FIXMAP_BASE doit suivre modules"
);
const _: () = assert!(
    KERNEL_HEAP_START.as_u64() >= FIXMAP_END.as_u64(),
    "KERNEL_HEAP_START doit suivre fixmap"
);
const _: () = assert!(
    DMA_MAP_BASE.as_u64() >= IPC_RING_MAP_END.as_u64(),
    "DMA_MAP_BASE doit suivre IPC_RING_MAP"
);
const _: () = assert!(
    KERNEL_REGION_START.as_u64() >= DMA_MAP_END.as_u64(),
    "KERNEL_REGION_START doit suivre DMA_MAP"
);
const _: () = assert!(
    USER_END.as_u64() < PHYS_MAP_BASE.as_u64(),
    "Espace utilisateur doit terminer avant l'espace noyau"
);
const _: () = assert!(
    USER_STACK_TOP.as_u64() < USER_END.as_u64(),
    "USER_STACK_TOP doit être dans l'espace utilisateur"
);
const _: () = assert!(
    KERNEL_REGION_START.as_u64().wrapping_add(KERNEL_REGION_SIZE) == 0,
    "KERNEL_REGION doit finir l'espace d'adressage"
);
