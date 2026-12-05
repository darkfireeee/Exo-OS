//! regions.rs — ACPI RSDP detection + special region marking.
//!
//! This module locates:
//!   - The ACPI RSDP (Root System Description Pointer) from both paths:
//!       * UEFI: EFI Configuration Table (GUID EFI_ACPI_20_TABLE_GUID)
//!       * BIOS: Scan of the 0xE0000–0xFFFFF region (Extended BIOS Data Area + ROM)
//!   - The GOP framebuffer (retrieved via `crate::display::framebuffer`)
//!   - Kernel regions (code/data) after ELF loading
//!
//! RULE BOOT-04: All special regions must be explicitly marked
//!   BEFORE passing the map to the kernel.
//!
//! The RSDP signature is "RSD PTR " (8 bytes, including trailing space).
//! Two versions:
//!   - ACPI 1.0 (20 bytes) — checksum only
//!   - ACPI 2.0+ (36 bytes) — checksum + extended checksum
//!
//! DOC ref: ACPI Spec 6.5 § 5.2.5 "Root System Description Pointer (RSDP)"

use super::map::{MemoryKind, MemoryRegion, MemoryMap};

// ─── RSDP Signature ──────────────────────────────────────────────────────────

/// ASCII signature of the ACPI RSDP: "RSD PTR " (with trailing space).
const RSDP_SIGNATURE: [u8; 8] = *b"RSD PTR ";

/// ACPI 1.0 RSDP structure (20 bytes).
#[repr(C, packed)]
#[allow(dead_code)]
struct Rsdp1 {
    signature:  [u8; 8],
    checksum:   u8,
    oem_id:     [u8; 6],
    revision:   u8,
    rsdt_addr:  u32,
}

/// ACPI 2.0+ RSDP structure (36 bytes).
#[repr(C, packed)]
#[allow(dead_code)]
struct Rsdp2 {
    v1:              Rsdp1,
    length:          u32,
    xsdt_addr:       u64,
    ext_checksum:    u8,
    _reserved:       [u8; 3],
}

// ─── RSDP Validation ─────────────────────────────────────────────────────────

/// Validates the ACPI 1.0 RSDP checksum (first 20 bytes must sum to 0 mod 256).
fn validate_rsdp_v1_checksum(base: *const u8) -> bool {
    // SAFETY: Caller guarantees that `base` points to ≥ 20 readable bytes.
    let sum: u8 = (0..20usize).fold(0u8, |acc, i| acc.wrapping_add(unsafe { *base.add(i) }));
    sum == 0
}

/// Validates the extended ACPI 2.0+ RSDP checksum (first 36 bytes).
fn validate_rsdp_v2_checksum(base: *const u8) -> bool {
    // SAFETY: Caller guarantees that `base` points to ≥ 36 readable bytes.
    let sum: u8 = (0..36usize).fold(0u8, |acc, i| acc.wrapping_add(unsafe { *base.add(i) }));
    sum == 0
}

/// Checks if the address points to a valid RSDP.
/// Returns `Some(phys_addr)` if valid, `None` otherwise.
///
/// SAFETY: `addr` must point to readable memory (≥ 36 bytes).
unsafe fn probe_rsdp(addr: u64) -> Option<u64> {
    let ptr = addr as *const u8;

    // 1. Check signature
    let sig = unsafe { core::slice::from_raw_parts(ptr, 8) };
    if sig != RSDP_SIGNATURE {
        return None;
    }

    // 2. Check that revision is known (0 = ACPI 1.0, ≥ 2 = ACPI 2.0+)
    let revision = unsafe { *ptr.add(15) };

    // 3. Validate checksum depending on version
    if revision == 0 {
        // ACPI 1.0
        if validate_rsdp_v1_checksum(ptr) {
            return Some(addr);
        }
    } else {
        // ACPI 2.0+ — validate both checksums
        if validate_rsdp_v1_checksum(ptr) && validate_rsdp_v2_checksum(ptr) {
            return Some(addr);
        }
    }

    None
}

// ─── UEFI Search ─────────────────────────────────────────────────────────────

/// GUID EFI_ACPI_20_TABLE_GUID = {8868E871-E4F1-11D3-BC22-0080C73C8881}
#[cfg(feature = "uefi-boot")]
const EFI_ACPI_20_TABLE_GUID: uefi::Guid = uefi::guid!("8868E871-E4F1-11D3-BC22-0080C73C8881");

/// GUID EFI_ACPI_TABLE_GUID (ACPI 1.0) = {EB9D2D30-2D88-11D3-9A16-0090273FC14D}
#[cfg(feature = "uefi-boot")]
const EFI_ACPI_10_TABLE_GUID: uefi::Guid = uefi::guid!("EB9D2D30-2D88-11D3-9A16-0090273FC14D");

/// Searches for the RSDP from the UEFI Configuration Table.
///
/// Priority: ACPI 2.0+ > ACPI 1.0.
/// This function must be called BEFORE ExitBootServices (SystemTable accessible).
#[cfg(feature = "uefi-boot")]
pub fn find_acpi_rsdp_uefi(
    system_table: &uefi::table::SystemTable<uefi::table::Boot>,
) -> Option<u64> {
    let config_tables = system_table.config_table();

    // Priority 1: ACPI 2.0+ GUID
    for entry in config_tables.iter() {
        if entry.guid == EFI_ACPI_20_TABLE_GUID {
            let addr = entry.address as u64;
            // SAFETY: The UEFI entry points to the RSDP table in firmware memory.
            return unsafe { probe_rsdp(addr) };
        }
    }

    // Priority 2: ACPI 1.0 GUID
    for entry in config_tables.iter() {
        if entry.guid == EFI_ACPI_10_TABLE_GUID {
            let addr = entry.address as u64;
            // SAFETY: same.
            return unsafe { probe_rsdp(addr) };
        }
    }

    None
}

// ─── BIOS Search ─────────────────────────────────────────────────────────────

/// BIOS scan area for RSDP (ACPI Spec § 5.2.5.1).
/// The ACPI spec mentions two areas:
///   1. The first 1 KiB of the Extended BIOS Data Area (EBDA, pointed to by 0x40E)
///   2. The ROM area 0xE0000 – 0xFFFFF (128 KiB) on 16-byte boundary
const BIOS_RSDP_SCAN_EBDA_PTR: u64 = 0x40E;  // EBDA pointer in BDA
const BIOS_RSDP_SCAN_ROM_START: u64 = 0xE_0000;
const BIOS_RSDP_SCAN_ROM_END:   u64 = 0x10_0000;
const RSDP_ALIGNMENT: u64 = 16; // RSDP aligned to 16 bytes

/// Searches for the RSDP in the BIOS area.
/// Must be called from exoboot_main_bios() after entering long mode.
pub fn find_acpi_rsdp_bios() -> Option<u64> {
    // ── 1. Try EBDA ───────────────────────────────────────────────────────
    let ebda_seg = unsafe {
        // The word at 0x40E contains the EBDA segment (multiplied by 16 = physical address)
        core::ptr::read_volatile(BIOS_RSDP_SCAN_EBDA_PTR as *const u16) as u64
    };
    let ebda_phys = ebda_seg << 4; // Segment → physical address

    // Scan the first 1 KiB of the EBDA on 16-byte boundaries
    if ebda_phys >= 0x1000 && ebda_phys < 0xA_0000 {
        let ebda_end = ebda_phys + 1024;
        let mut addr = ebda_phys;
        while addr + 20 <= ebda_end {
            // SAFETY: EBDA area — real memory accessible in long mode.
            if let Some(rsdp) = unsafe { probe_rsdp(addr) } {
                return Some(rsdp);
            }
            addr += RSDP_ALIGNMENT;
        }
    }

    // ── 2. Scan ROM area 0xE0000 – 0xFFFFF ───────────────────────────────
    let mut addr = BIOS_RSDP_SCAN_ROM_START;
    while addr + 20 <= BIOS_RSDP_SCAN_ROM_END {
        // SAFETY: ROM area — readable in long mode (identity-mapped by stage2.asm).
        if let Some(rsdp) = unsafe { probe_rsdp(addr) } {
            return Some(rsdp);
        }
        addr += RSDP_ALIGNMENT;
    }

    None
}

// ─── Special Regions Marking in MemoryMap ────────────────────────────────────

/// Options for marking special regions.
pub struct SpecialRegionsConfig {
    /// Physical start address of kernel code.
    pub kernel_phys_base:  u64,
    /// Total size of kernel code + data in bytes.
    pub kernel_phys_size:  u64,
    /// Physical address of the framebuffer.
    pub framebuffer_base:  Option<u64>,
    /// Size of the framebuffer in bytes.
    pub framebuffer_size:  Option<u64>,
    /// Physical address of the page table pool.
    pub page_tables_base:  u64,
    /// Size of the page table pool.
    pub page_tables_size:  usize,
}

/// Marks special regions in the memory map.
///
/// Overlapping existing regions are split if necessary.
/// This operation produces the final map passed in BootInfo.
///
/// RULE BOOT-04: Called after collect_*_memory_map() and before handoff.
pub fn mark_special_regions(
    map: &mut MemoryMap,
    cfg: &SpecialRegionsConfig,
) {
    // Mark kernel code/data
    if cfg.kernel_phys_size > 0 {
        let _ = map.add_region(MemoryRegion::new(
            cfg.kernel_phys_base,
            cfg.kernel_phys_size,
            MemoryKind::KernelCode,
        ));
    }

    // Mark framebuffer
    if let (Some(fb_base), Some(fb_size)) = (cfg.framebuffer_base, cfg.framebuffer_size) {
        if fb_size > 0 {
            let _ = map.add_region(MemoryRegion::new(
                fb_base,
                fb_size,
                MemoryKind::Framebuffer,
            ));
        }
    }

    // Mark page table pool
    if cfg.page_tables_size > 0 {
        let _ = map.add_region(MemoryRegion::new(
            cfg.page_tables_base,
            cfg.page_tables_size as u64,
            MemoryKind::PageTables,
        ));
    }
}

/// Marks the region containing BootInfo itself in the map.
/// BootInfo is allocated by the bootloader — the kernel can reclaim it after reading.
pub fn mark_boot_info_region(map: &mut MemoryMap, boot_info_phys: u64, boot_info_size: usize) {
    let _ = map.add_region(MemoryRegion::new(
        boot_info_phys,
        boot_info_size as u64,
        MemoryKind::BootloaderReclaimable,
    ));
}
