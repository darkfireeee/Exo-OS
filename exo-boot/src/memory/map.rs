//! map.rs — Consolidate E820 + UEFI Memory Map → unified BootInfo format.
//!
//! RULE BOOT-04 (DOC10):
//!   "Memory identified with EXACT type before handoff.
//!    KernelCode ≠ KernelData ≠ Bootloader reclaimable."
//!
//! This module converts two memory map sources into a single format:
//!   - UEFI Memory Map (GetMemoryMap()) → used on x86_64-unknown-uefi
//!   - E820 (INT 15h AX=E820h by stage2) → used on BIOS
//!
//! Final format (MemoryRegion[]) passed in BootInfo.
//! The kernel (kernel/src/arch/x86_64/boot/early_init.rs) stores this array
//! in its buddy allocator.
//!
//! HANDOFF CONTRACT: This format is the formal bootloader→kernel contract.
//! Any change here MUST be synchronized with early_init.rs.

use super::{MAX_MEMORY_REGIONS, PAGE_SIZE};
use arrayvec::ArrayVec;

// ─── Memory Region Types ────────────────────────────────────────────────────

/// Memory map region classification.
///
/// RULE BOOT-04: each type must be distinct and unambiguous.
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemoryKind {
    /// **Empty / uninitialized** slot (discriminant 0). Present so that
    /// zero-initializing `BootInfo` (`new()` via `zeroed`, and the `ZEROED` const)
    /// produces a **valid** `MemoryKind` — without this variant, a tag of 0 is an
    /// invalid enum value (runtime UB, and const-eval error E0080).
    /// Never a usable region: the kernel only reads the first
    /// `memory_region_count` entries, which are never `Empty`.
    Empty           = 0,
    /// Free RAM — given to the kernel's buddy allocator.
    Usable          = 1,
    /// Kernel code and data loaded by the bootloader.
    KernelCode      = 2,
    /// Initial kernel stack and heap.
    KernelData      = 3,
    /// Bootloader code — can be reclaimed by the kernel after init.
    /// The kernel should free these pages after processing BootInfo.
    BootloaderReclaimable = 4,
    /// Initial page tables (bootloader) — reclaimable after kernel init.
    PageTables      = 5,
    /// ACPI data — the kernel can read and then free it.
    AcpiReclaimable = 6,
    /// Non-volatile ACPI data (NVRAM) — preserved.
    AcpiNvs         = 7,
    /// Defective or reserved region — DO NOT allocate.
    Reserved        = 8,
    /// GOP framebuffer — mapped by kernel/fs/tty.
    Framebuffer     = 9,
    /// Hardware MMIO space — DO NOT allocate.
    Mmio            = 10,
    /// Unknown or firmware-specific region — DO NOT allocate as a precaution.
    Unknown         = 255,
}

impl MemoryKind {
    /// Returns `true` if this region can be allocated by the kernel.
    #[inline]
    pub fn is_usable_by_kernel(self) -> bool {
        matches!(self, Self::Usable | Self::BootloaderReclaimable | Self::AcpiReclaimable)
    }

    /// Returns `true` if this region must be preserved (never overwritten).
    #[inline]
    pub fn must_preserve(self) -> bool {
        matches!(self, Self::AcpiNvs | Self::Reserved | Self::Mmio | Self::Framebuffer)
    }
}

// ─── Memory Region Structure ────────────────────────────────────────────────

/// Memory region in the bootloader's map.
///
/// RULE BOOT-03: all fields initialized (zero-fill if unused).
/// `repr(C)`: stable ABI layout for passing to the kernel.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct MemoryRegion {
    /// Start physical address (page-aligned — RULE: always a multiple of PAGE_SIZE).
    pub base:   u64,
    /// Size in bytes (multiple of PAGE_SIZE).
    pub length: u64,
    /// Region type.
    pub kind:   MemoryKind,
    /// Padding to align to 16 bytes (stable ABI).
    pub _pad:   u32,
}

const _: () = assert!(core::mem::size_of::<MemoryRegion>() == 24, "MemoryRegion doit faire 24 bytes");

impl MemoryRegion {
    /// Builds a page-aligned `MemoryRegion`.
    pub fn new(base: u64, length: u64, kind: MemoryKind) -> Self {
        // Align base up and end down
        let aligned_base   = align_up(base, PAGE_SIZE as u64);
        let end            = base + length;
        let aligned_end    = align_down(end, PAGE_SIZE as u64);
        let aligned_length = aligned_end.saturating_sub(aligned_base);

        Self {
            base:   aligned_base,
            length: aligned_length,
            kind,
            _pad:   0,
        }
    }

    /// End physical address of the region.
    #[inline]
    pub fn end(&self) -> u64 { self.base + self.length }

    /// `true` if this region contains the physical address `addr`.
    #[inline]
    pub fn contains(&self, addr: u64) -> bool {
        addr >= self.base && addr < self.end()
    }

    /// `true` if the region is valid (aligned base and length, non-zero).
    #[inline]
    pub fn is_valid(&self) -> bool {
        self.length > 0 && self.base % PAGE_SIZE as u64 == 0
    }
}

// ─── MemoryMap ────────────────────────────────────────────────────────────────

/// Consolidated bootloader memory map.
/// Static size — no heap allocation required.
pub struct MemoryMap {
    regions: ArrayVec<MemoryRegion, MAX_MEMORY_REGIONS>,
    /// Total free RAM available to the kernel (in bytes).
    total_usable: u64,
    /// Total number of listed bytes (all types combined).
    total_detected: u64,
}

impl MemoryMap {
    fn new() -> Self {
        Self {
            regions:        ArrayVec::new(),
            total_usable:   0,
            total_detected: 0,
        }
    }

    /// Adds a region, merging it with adjacent regions of the same type if possible.
    pub fn add_region(&mut self, region: MemoryRegion) -> Result<(), MemoryMapError> {
        if !region.is_valid() { return Ok(()); } // Ignore invalid regions
        if region.length == 0 { return Ok(()); }

        // Sort by base address
        let insert_pos = self.regions.partition_point(|r| r.base < region.base);

        if self.regions.is_full() {
            // Try to merge with an adjacent region before inserting
            if insert_pos > 0 {
                let prev = &mut self.regions[insert_pos - 1];
                if prev.kind == region.kind && prev.end() == region.base {
                    prev.length += region.length;
                    self.update_totals(&region);
                    return Ok(());
                }
            }
            return Err(MemoryMapError::TooManyRegions {
                count: self.regions.len(),
                max:   MAX_MEMORY_REGIONS,
            });
        }

        self.update_totals(&region);
        // SAFETY: Verified not full above.
        self.regions.insert(insert_pos, region);
        Ok(())
    }

    fn update_totals(&mut self, region: &MemoryRegion) {
        self.total_detected += region.length;
        if region.kind.is_usable_by_kernel() {
            self.total_usable += region.length;
        }
    }

    /// Returns the slice of regions for BootInfo.
    #[inline]
    pub fn regions_slice(&self) -> &[MemoryRegion] {
        self.regions.as_slice()
    }

    /// Free RAM available to the kernel (bytes).
    #[inline]
    pub fn total_usable_bytes(&self) -> u64 { self.total_usable }

    /// Number of regions in the map.
    #[inline]
    pub fn region_count(&self) -> usize { self.regions.len() }
}

// ─── UEFI Memory Map Conversion ──────────────────────────────────────────────

/// Raw UEFI memory map before conversion.
#[cfg(feature = "uefi-boot")]
pub struct RawUefiMemoryMap {
    pub entries: arrayvec::ArrayVec<crate::uefi::services::UefiMemoryDescriptorCompact, 1024>,
    pub key:     usize,
}

/// Converts the raw UEFI memory map to an Exo-OS MemoryMap.
/// Returns the UEFI key (for ExitBootServices) and the MemoryMap.
///
/// RULE BOOT-04: UEFI types are mapped to Exo-OS types EXACTLY.
#[cfg(feature = "uefi-boot")]
pub fn convert_uefi_memory_map(raw: RawUefiMemoryMap) -> (usize, MemoryMap) {
    let mut map = MemoryMap::new();

    for desc in &raw.entries {
        let kind = uefi_type_to_exo_kind(desc.memory_type);
        let region = MemoryRegion::new(
            desc.physical_start,
            desc.number_of_pages * PAGE_SIZE as u64,
            kind,
        );
        let _ = map.add_region(region);
    }

    (raw.key, map)
}

/// Collects the UEFI memory map via GetMemoryMap().
#[cfg(feature = "uefi-boot")]
pub fn collect_uefi_memory_map(
    bt: &uefi::table::boot::BootServices,
) -> Result<RawUefiMemoryMap, MemoryMapError> {
    let raw_buf = crate::uefi::services::get_memory_map_raw(bt)
        .map_err(|_| MemoryMapError::CollectFailed)?;
    Ok(RawUefiMemoryMap {
        entries: raw_buf.entries,
        key:     raw_buf.key,
    })
}

/// Maps a UEFI memory type (EFI_MEMORY_TYPE) to an Exo-OS MemoryKind.
/// Based on UEFI spec 2.10 § 7.2 Memory Allocation Services.
#[cfg(feature = "uefi-boot")]
fn uefi_type_to_exo_kind(uefi_type: u32) -> MemoryKind {
    match uefi_type {
        0  => MemoryKind::Reserved,          // EfiReservedMemoryType
        1  => MemoryKind::BootloaderReclaimable, // EfiLoaderCode (bootloader itself)
        2  => MemoryKind::BootloaderReclaimable, // EfiLoaderData
        3  => MemoryKind::BootloaderReclaimable, // EfiBootServicesCode
        4  => MemoryKind::BootloaderReclaimable, // EfiBootServicesData
        5  => MemoryKind::Reserved,          // EfiRuntimeServicesCode — preserve
        6  => MemoryKind::Reserved,          // EfiRuntimeServicesData — preserve
        7  => MemoryKind::Usable,            // EfiConventionalMemory — free RAM
        8  => MemoryKind::Reserved,          // EfiUnusableMemory — defective
        9  => MemoryKind::AcpiReclaimable,   // EfiACPIReclaimMemory
        10 => MemoryKind::AcpiNvs,           // EfiACPIMemoryNVS
        11 => MemoryKind::Mmio,              // EfiMemoryMappedIO
        12 => MemoryKind::Mmio,              // EfiMemoryMappedIOPortSpace
        13 => MemoryKind::Reserved,          // EfiPalCode (Itanium PAL — x86 use)
        14 => MemoryKind::Usable,            // EfiPersistentMemory (free NVDIMM)
        _  => MemoryKind::Unknown,
    }
}

// ─── E820 Conversion (BIOS) ──────────────────────────────────────────────────

/// Structure of an E820 entry as populated by stage2.asm.
/// Must match EXACTLY the format used in detect_e820 (stage2.asm).
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct E820Entry {
    /// Base address of the region.
    pub base:   u64,
    /// Size of the region in bytes.
    pub length: u64,
    /// E820 type (1=Usable, 2=Reserved, 3=ACPI Reclaimable, 4=ACPI NVS, 5=Bad).
    pub kind:   u32,
    /// ACPI 3.0 extension (bit 0: ignore if 0, bit 1: non-volatile).
    pub acpi3_attrs: u32,
}

/// Builds a MemoryMap from the E820 buffer populated by stage2.asm.
///
/// SAFETY: `buffer_addr` must point to a valid array of `entry_count`
/// `E820Entry` structures. Guaranteed by the contract with stage2.asm.
pub fn collect_bios_memory_map(
    buffer_addr:  u64,
    entry_count:  u32,
) -> Result<MemoryMap, MemoryMapError> {
    let mut map = MemoryMap::new();

    if entry_count == 0 {
        return Err(MemoryMapError::Empty);
    }
    if entry_count > MAX_MEMORY_REGIONS as u32 {
        return Err(MemoryMapError::TooManyRegions {
            count: entry_count as usize,
            max:   MAX_MEMORY_REGIONS,
        });
    }

    // SAFETY: Guaranteed by the contract with stage2.asm — valid buffer and known size.
    let entries = unsafe {
        core::slice::from_raw_parts(
            buffer_addr as *const E820Entry,
            entry_count as usize,
        )
    };

    for entry in entries {
        // Ignore entries with ACPI3 Attribute Bit 0 = 0 (ignore if absent)
        // Bit 0 of acpi3_attrs = 0 AND entry has attrs → ignore
        // (Bit 0 = 1 or no ACPI3 attrs → process)
        if entry.acpi3_attrs & 1 == 0 && entry.acpi3_attrs != 0 {
            continue;
        }

        let kind = e820_type_to_exo_kind(entry.kind);
        let region = MemoryRegion::new(entry.base, entry.length, kind);
        map.add_region(region)?;
    }

    if map.region_count() == 0 {
        return Err(MemoryMapError::Empty);
    }

    Ok(map)
}

/// Maps an E820 type to an Exo-OS MemoryKind.
fn e820_type_to_exo_kind(e820_type: u32) -> MemoryKind {
    match e820_type {
        1 => MemoryKind::Usable,
        2 => MemoryKind::Reserved,
        3 => MemoryKind::AcpiReclaimable,
        4 => MemoryKind::AcpiNvs,
        5 => MemoryKind::Reserved,       // E820_TYPE_UNUSABLE (defective)
        _ => MemoryKind::Unknown,
    }
}

// ─── Arithmetic Helpers ──────────────────────────────────────────────────────

/// Aligns `val` up to `align` (must be a power of 2).
#[inline]
pub fn align_up(val: u64, align: u64) -> u64 {
    debug_assert!(align.is_power_of_two());
    (val + align - 1) & !(align - 1)
}

/// Aligns `val` down to `align` (must be a power of 2).
#[inline]
pub fn align_down(val: u64, align: u64) -> u64 {
    debug_assert!(align.is_power_of_two());
    val & !(align - 1)
}

// ─── Errors ───────────────────────────────────────────────────────────────────

#[derive(Debug)]
pub enum MemoryMapError {
    /// No memory entries (invalid firmware or buffer).
    Empty,
    /// More than MAX_MEMORY_REGIONS regions — extremely fragmented memory configuration.
    TooManyRegions { count: usize, max: usize },
    /// Error during collection from firmware (UEFI GetMemoryMap failed).
    CollectFailed,
}

impl core::fmt::Display for MemoryMapError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Empty => write!(f, "Carte mémoire vide — firmware défectueux"),
            Self::TooManyRegions { count, max } =>
                write!(f, "Trop de régions mémoire : {} > {}", count, max),
            Self::CollectFailed =>
                write!(f, "Échec de GetMemoryMap() UEFI"),
        }
    }
}
