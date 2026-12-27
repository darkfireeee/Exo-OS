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
//!   "KASLR: the kernel draws its own address, with the entropy that exo-boot gives it."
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
    /// RULE BOOT-07: the kernel draws its place with it.
    pub entropy:             [u8; 64],
    // ── Kernel load info ─────────────────────────────────────────────────
    /// Physical base address where the kernel is loaded.
    pub kernel_physical_base: u64,
    /// Offset of the entry point from `kernel_physical_base`.
    pub kernel_entry_offset:  u64,
    /// Physical address of the original ELF image (before relocation).
    pub kernel_elf_phys:      u64,
    /// Size of the ELF image in bytes.
    pub kernel_elf_size:      u64,
    // ── Boot configuration ───────────────────────────────────────────────
    /// Boot flags: see `boot_flags`.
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
    // ── Programs of the system ───────────────────────────────────────────
    /// Key that verified the kernel, and that must verify the list of the programs of the root
    /// filesystem. Zero: unsigned programs are accepted (`secure_boot_required=false`).
    pub system_key:           [u8; 32],
    /// Security version of the kernel. An older list is refused.
    pub security_version:     u64,
    // ── Encrypted root disk ─────────────────────────────────────────────────
    /// 1: `disk_key` opens the root disk. The kernel erases both.
    pub has_disk_key:         u64,
    pub disk_key:             [u8; 32],
    // ── Reserved ─────────────────────────────────────────────────────────
    /// Reserved fields — MUST be zero (RULE BOOT-03).
    pub _reserved:            [u64; 6],
}

/// BootInfo.boot_flags flags
pub mod boot_flags {
    // Bit 0 is not used any more.
    /// UEFI Secure Boot is enforcing: the firmware checked the bootloader itself.
    pub const SECURE_BOOT_ACTIVE:  u64 = 1 << 1;
    /// UEFI path (vs BIOS).
    pub const UEFI_BOOT:           u64 = 1 << 2;
    /// ACPI 2.0+ RSDP found (vs 1.0 or absent).
    pub const ACPI2_PRESENT:       u64 = 1 << 3;
    /// GOP framebuffer available.
    pub const FRAMEBUFFER_PRESENT: u64 = 1 << 4;
    /// The kernel signature was checked by the bootloader and is valid.
    pub const KERNEL_VERIFIED:     u64 = 1 << 5;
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

/// Null, 64-bit code (0x08) and data (0x10): the selectors expected by `_start_uefi`.
static HANDOFF_GDT: [u64; 3] = [0, 0x00af_9a00_0000_ffff, 0x00cf_9200_0000_ffff];

#[repr(C, packed)]
struct Gdtr {
    limit: u16,
    base: u64,
}

/// Stops depending on memory owned by the firmware: interrupts off, own GDT, own page tables.
///
/// The kernel may then be copied over the memory of the former boot services.
///
/// # Safety
/// Boot services must be exited. This program, its stack and everything it uses afterwards must
/// be mapped by `page_tables`.
pub unsafe fn leave_firmware_environment(page_tables: &PageTablesSetup) {
    let gdtr = Gdtr {
        limit: (core::mem::size_of_val(&HANDOFF_GDT) - 1) as u16,
        base: HANDOFF_GDT.as_ptr() as u64,
    };
    // SAFETY: flat segments identical to the firmware's, and an identity mapping of all that is
    // in use (caller's contract).
    unsafe {
        core::arch::asm!(
            "cli",
            "lgdt [{gdtr}]",
            "mov ds, {data:x}",
            "mov es, {data:x}",
            "mov ss, {data:x}",
            "push 0x08",
            "lea {tmp}, [rip + 2f]",
            "push {tmp}",
            "retfq",
            "2:",
            "mov cr3, {pml4}",
            gdtr = in(reg) &gdtr,
            data = in(reg) 0x10u64,
            pml4 = in(reg) page_tables.pml4_phys,
            tmp = out(reg) _,
        );
    }
}

/// Transfers control to the kernel: the bootloader's POINT OF NO RETURN.
///
/// `_start_uefi` receives EAX = EXOBOOT_MAGIC_U32 and RBX = physical address of BootInfo.
///
/// # Safety
/// [`leave_firmware_environment`] must have been called, the kernel loaded, and `entry_point` be
/// the physical address of its `_start_uefi`.
pub unsafe fn handoff_to_kernel(boot_info: *const BootInfo, entry_point: u64) -> ! {
    // RULE BOOT-06: `jmp`, not `call`.
    // SAFETY: caller's contract.
    unsafe {
        core::arch::asm!(
            "mov rbx, {boot_info}",
            "jmp {entry}",
            boot_info = in(reg) boot_info as u64,
            entry     = in(reg) entry_point,
            in("eax") EXOBOOT_MAGIC_U32,
            options(noreturn),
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
