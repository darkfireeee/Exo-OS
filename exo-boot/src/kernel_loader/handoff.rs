//! handoff.rs — BootInfo structure + control transfer to the kernel.
//!
//! RULE BOOT-03 (DOC10):
//!   "BootInfo = formal bootloader→kernel contract.
//!    All fields initialized, zero-fill reserved."
//!
//! RULE BOOT-06:
//!   "ExitBootServices = point of no return. Past this point,
//!    the bootloader can no longer call UEFI services."
//!
//! RULE BOOT-07:
//!   "KASLR: the kernel is loaded at a randomized address.
//!    exo-boot computes kaslr_base, applies relocations, then jumps."
//!
//! The kernel receives `BootInfo` via its first argument (RDI register in SysV ABI).
//! The structure must reside in accessible physical memory (identity-mapped).
//!
//! CONTRACT: This file is the source of truth for the BootInfo format.
//!  Any change must be synchronized with:
//!    kernel/src/arch/x86_64/boot/early_init.rs
//!    (notably with BOOT_INFO_MAGIC and the field layout)

use crate::memory::map::MemoryRegion;
use crate::memory::MAX_MEMORY_REGIONS;
use crate::memory::paging::PageTablesSetup;

// ─── Magic & Version ──────────────────────────────────────────────────────────

/// BootInfo magic number — "EXOOS_BO" in little-endian ASCII.
/// Verified by the kernel at startup.
pub const BOOT_INFO_MAGIC: u64 = 0x4F42_5F53_4F4F_5845; // "EXOOS_BO"

/// 32-bit magic passed in EAX → RDI so the kernel detects exo-boot.
/// = first 4 bytes of BOOT_INFO_MAGIC ("EXOO" LE).
/// Synchronized with kernel/src/arch/x86_64/boot/memory_map.rs::EXOBOOT_MAGIC_U32.
pub const EXOBOOT_MAGIC_U32: u32 = 0x4F4F_5845; // "EXOO"

/// BootInfo format version. Incremented if the structure changes.
pub const BOOT_INFO_VERSION: u32 = 2;

// ─── FramebufferInfo ─────────────────────────────────────────────────────────

/// Framebuffer pixel format.
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PixelFormat {
    /// R8G8B8X8 (unused trailing byte).
    Rgbx = 0,
    /// B8G8R8X8 (unused trailing byte).
    Bgrx = 1,
    /// Custom masks (rare — some exotic firmware).
    Custom = 2,
    /// No linear framebuffer available.
    None = 0xFFFF_FFFF,
}

/// Framebuffer information passed to the kernel.
/// Allows the kernel to draw to the screen without firmware calls.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct FramebufferInfo {
    /// Physical start address of the framebuffer (linear).
    pub phys_addr:  u64,
    /// Width in pixels.
    pub width:      u32,
    /// Height in pixels.
    pub height:     u32,
    /// Stride in pixels (may be > width if line padding is present).
    pub stride:     u32,
    /// Depth in bits per pixel (typically 32).
    pub bpp:        u32,
    /// Pixel format.
    pub format:     PixelFormat,
    /// Total size of the framebuffer in bytes.
    pub size_bytes: u64,
}

impl FramebufferInfo {
    /// Builds an "absent" FramebufferInfo (None format).
    pub const fn absent() -> Self {
        Self {
            phys_addr:  0,
            width:      0,
            height:     0,
            stride:     0,
            bpp:        0,
            format:     PixelFormat::None,
            size_bytes: 0,
        }
    }

    /// Returns `true` if a valid framebuffer is present.
    pub fn is_present(&self) -> bool {
        self.format != PixelFormat::None && self.phys_addr != 0 && self.size_bytes > 0
    }

    /// Bytes per line (stride × bpp/8).
    pub fn bytes_per_line(&self) -> u32 {
        self.stride * (self.bpp / 8)
    }
}

// ─── BootInfo ────────────────────────────────────────────────────────────────

/// Bootloader → kernel handoff structure.
///
/// `repr(C)` required — stable ABI layout, verified by the kernel.
/// Total size: approximately 8 KiB (dominated by the memory_regions array).
///
/// RULE BOOT-03: All fields MUST be initialized.
///   Use `BootInfo::new()` then populate the fields.
#[repr(C, align(4096))]
pub struct BootInfo {
    // ── Header ───────────────────────────────────────────────────────────
    /// Magic number — BOOT_INFO_MAGIC.
    /// First field checked by the kernel — offset 0.
    pub magic:               u64,
    /// Format version — BOOT_INFO_VERSION.
    pub version:             u32,
    /// Number of valid entries in `memory_regions`.
    pub memory_region_count: u32,
    // ── Memory map ──────────────────────────────────────────────────────
    /// Memory regions. Only the first `memory_region_count` entries are valid.
    pub memory_regions:      [MemoryRegion; MAX_MEMORY_REGIONS],
    // ── Framebuffer ─────────────────────────────────────────────────────
    /// Framebuffer information (or `absent()` if no GOP).
    pub framebuffer:         FramebufferInfo,
    // ── ACPI ────────────────────────────────────────────────────────────
    /// Physical address of the ACPI RSDP, or 0 if not found.
    pub acpi_rsdp:           u64,
    // ── Entropy ─────────────────────────────────────────────────────────
    /// 64 bytes of hardware entropy (EFI_RNG + RDRAND/RDSEED + TSC mixed).
    /// Used by the kernel for its internal PRNG.
    /// RULE BOOT-07: Collected BEFORE kaslr (uncontaminated).
    pub entropy:             [u8; 64],
    // ── Kernel load info ─────────────────────────────────────────────────
    /// Physical base address where the kernel is loaded (after KASLR).
    pub kernel_physical_base: u64,
    /// Offset of the entry point from `kernel_physical_base`.
    pub kernel_entry_offset:  u64,
    /// Physical address of the original ELF image (before relocation).
    pub kernel_elf_phys:      u64,
    /// Size of the ELF image in bytes.
    pub kernel_elf_size:      u64,
    // ── Boot configuration ───────────────────────────────────────────────
    /// Boot flags (bit 0: KASLR active, bit 1: Secure Boot active).
    pub boot_flags:           u64,
    /// TSC timestamp at collection time (useful for profiling).
    pub boot_tsc:             u64,
    // ── Disk layout & ExoFS (BootInfo v2) ────────────────────────────────
    pub exofs_root_phys:      u64,
    pub exofs_root_lba:       u64,
    pub exofs_root_sectors:   u64,
    pub exofs_data_phys:      u64,
    pub exofs_data_lba:       u64,
    pub exofs_data_sectors:   u64,
    pub disk_guid:            [u8; 16],
    pub boot_partition_guid:  [u8; 16],
    pub boot_from_usb:        u8,
    pub _pad_v2:              [u8; 7],
    pub nvme_controller_phys: u64,
    pub ahci_controller_phys: u64,
    // ── Reserved ─────────────────────────────────────────────────────────
    /// Reserved fields — MUST be zero (RULE BOOT-03).
    pub _reserved:            [u64; 16],
}

/// BootInfo.boot_flags flags
pub mod boot_flags {
    /// KASLR active (kernel loaded at a randomized address).
    pub const KASLR_ENABLED:       u64 = 1 << 0;
    /// Secure Boot verified and enabled.
    pub const SECURE_BOOT_ACTIVE:  u64 = 1 << 1;
    /// UEFI path (vs BIOS).
    pub const UEFI_BOOT:           u64 = 1 << 2;
    /// ACPI 2.0+ RSDP found (vs 1.0 or absent).
    pub const ACPI2_PRESENT:       u64 = 1 << 3;
    /// GOP framebuffer available.
    pub const FRAMEBUFFER_PRESENT: u64 = 1 << 4;
}

impl BootInfo {
    /// Builds a fully zero-initialized BootInfo with valid magic/version.
    ///
    /// RULE BOOT-03: All reserved fields are 0 by default.
    pub fn new() -> Self {
        // SAFETY: BootInfo is repr(C) and all fields are numeric — zero is valid.
        let mut bi: Self = unsafe { core::mem::zeroed() };
        bi.magic   = BOOT_INFO_MAGIC;
        bi.version = BOOT_INFO_VERSION;
        bi
    }

    /// Zero-initialization constant for statics.
    /// Used to initialize a static mut BootInfo without a function call.
    ///
    /// WARNING: `magic` and `version` are 0 — call `new()` to fix them.
    pub const ZEROED: Self = unsafe { core::mem::transmute([0u8; core::mem::size_of::<Self>()]) };

    /// Copies memory regions from a slice into BootInfo.
    /// Returns the number of copied regions.
    pub fn set_memory_regions(&mut self, regions: &[MemoryRegion]) -> usize {
        let count = regions.len().min(MAX_MEMORY_REGIONS);
        self.memory_regions[..count].copy_from_slice(&regions[..count]);
        self.memory_region_count = count as u32;
        count
    }

    /// Reads the current TSC timestamp and stores it in boot_tsc.
    pub fn record_tsc(&mut self) {
        self.boot_tsc = rdtsc();
    }

    /// Verifies basic structure integrity (magic + version).
    pub fn is_valid(&self) -> bool {
        self.magic == BOOT_INFO_MAGIC && self.version == BOOT_INFO_VERSION
    }
}

impl Default for BootInfo {
    fn default() -> Self { Self::new() }
}

// Static size checked at compile time (advisory — must not exceed 64 KiB)
const _BOOT_INFO_SIZE_OK: () = assert!(core::mem::size_of::<BootInfo>() <= 65536,
    "BootInfo dépasse 64 KiB — réduire MAX_MEMORY_REGIONS ou _reserved");

// ─── Handoff to Kernel ──────────────────────────────────────────────────────

/// Transfers control to the kernel.
///
/// This function is the final POINT OF NO RETURN of the bootloader.
///
/// PRECONDITIONS (verified by the caller):
///   1. `crate::uefi::exit::boot_services_active()` == false (RULE BOOT-06)
///   2. CR3 = page_tables.pml4_phys (identity [0-4GiB] + higher-half PML4[511])
///   3. 64-bit GDT loaded (CS = 0x08, DS/SS = 0x10)
///   4. Interrupts disabled (IF = 0)
///   5. `boot_info` accessible in physical memory (identity-mapped, < 4 GiB)
///
/// PARAMETERS:
///   - `boot_info`   : Reference to the statically allocated BootInfo structure.
///   - `entry_point` : Physical address (identity-mapped) of `_start_uefi`.
///   - `_kaslr_base` : Reserved / caller compatibility (unused in ASM).
///   - `page_tables` : Final page tables (pml4_phys for CR3).
///
/// CALLING CONVENTION (matches kernel `_start_uefi`, kernel/src/main.rs):
///   EAX = EXOBOOT_MAGIC_U32
///   RBX = BootInfo physical address
///   `_start_uefi` saves these values then joins `_start64`, which calls
///   kernel_main(mb2_magic, mb2_info, rsdp_phys=0).
///
/// # Safety
/// All preconditions MUST be satisfied before the call.
/// Undefined behavior if the kernel is not properly mapped.
pub unsafe fn handoff_to_kernel(
    boot_info:    *const BootInfo,
    entry_point:  u64,
    _kaslr_base:  u64,   // Kept for caller compatibility
    page_tables:  &PageTablesSetup,
) -> ! {
    // Load final page tables (identity [0-4GiB] + higher-half PML4[511])
    // SAFETY: pml4_phys is a valid pre-built PML4 table.
    unsafe {
        core::arch::asm!(
            "mov cr3, {pml4}",
            pml4 = in(reg) page_tables.pml4_phys,
            options(nostack, preserves_flags),
        );
    }

    // Calling convention matching kernel `_start_uefi`:
    //   EAX = EXOBOOT_MAGIC_U32, RBX = physical BootInfo. The 64-bit stub
    //   then joins `_start64` to set up the stack and call kernel_main.
    //
    // RULE BOOT-06: point of no return — `jmp`, not `call`.
    // SAFETY: entry_point is the validated kernel address, boot_info is initialized.
    unsafe {
        core::arch::asm!(
            "cli",
            "mov eax, {magic}",
            "mov rbx, {boot_info}",
            "xor edx, edx",
            "jmp {entry}",
            magic     = const EXOBOOT_MAGIC_U32,
            boot_info = in(reg) boot_info as u64,
            entry     = in(reg) entry_point,
            options(noreturn, nostack),
        );
    }
}

// ─── Utilities ───────────────────────────────────────────────────────────────

/// Reads the Time Stamp Counter (TSC).
#[inline]
pub fn rdtsc() -> u64 {
    let lo: u32;
    let hi: u32;
    // SAFETY: RDTSC is available on all post-Pentium x86_64 CPUs.
    unsafe {
        core::arch::asm!(
            "rdtsc",
            out("eax") lo,
            out("edx") hi,
            options(nostack, nomem),
        );
    }
    ((hi as u64) << 32) | lo as u64
}

/// Computes the higher-half virtual address of a kernel loaded at `phys_base`.
#[inline]
pub fn kernel_virtual_base(phys_base: u64) -> u64 {
    phys_base + crate::memory::KERNEL_HIGHER_HALF_BASE
}
