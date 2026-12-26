// kernel/src/arch/x86_64/boot/memory_map.rs
//
// ═══════════════════════════════════════════════════════════════════════════════
// BOOT MEMORY MAP BRIDGE ↔ MEMORY/ — x86_64
// ═══════════════════════════════════════════════════════════════════════════════
//
// This module translates the physical memory described by the bootloader (Multiboot2
// or UEFI) into calls to the memory/ subsystem to initialize allocators.
//
// ## Initialization Sequence (Rule MEM-02, DOC2)
//
//   1. EmergencyPool::init()           — FIRST, before any allocator
//   2. init_memory_subsystem_multiboot2() or init_memory_subsystem_uefi()
//      a. init_phase1_bitmap(total_phys_start, total_phys_end)
//      b. For each `Usable` region in E820:
//         init_phase2_free_region(start, end)
//   3. init_phase3_slab_slub()         — after physmap
//   4. init_phase4_numa(nodes_mask)    — after ACPI topology
//   5. KernelAddressSpace::init()      — kernel PML4
//   6. memory_iface::init_memory_integration() — IPI TLB sender

use crate::arch::x86_64::boot::multiboot2::{MmapEntry, Multiboot2Info};
use crate::exophoenix::ssr;
use crate::memory::core::AllocError;
use crate::memory::core::{AllocFlags, Frame, PageFlags, PhysAddr, ZoneType, HUGE_PAGE_SIZE, PAGE_SIZE, ZONE_DMA32_END};
use crate::memory::physical::allocator::{
    init_phase1_bitmap, init_phase2_free_region, init_phase2b_buddy_free_region,
    init_phase3_slab_slub, init_phase4_numa, register_slab_page_provider, SlabPageProvider, BOOTSTRAP_BITMAP, BUDDY,
};
use crate::memory::physical::frame::descriptor::{FrameDescriptorTable, FRAME_DESCRIPTORS};
use crate::memory::virt::page_table::{
    phys_to_table_mut, read_cr3, write_cr3, FrameAllocatorForWalk, PageTableEntry,
};

const _: () = assert!(
    crate::memory::core::layout::PHYS_MAP_SIZE as u64
        >= crate::arch::constants::PHYSMAP_INITIAL_COVERAGE_BYTES,
    "physmap must cover at least CORR-76 initial memory"
);

// ─────────────────────────────────────────────────────────────────────────────
// PHYSICAL PAGE PROVIDER FOR SLAB (bootstrap)
// ─────────────────────────────────────────────────────────────────────────────

/// Implementation of SlabPageProvider using buddy as soon as ready,
/// with bootstrap bitmap fallback only if buddy is not yet initialized.
///
/// This prevents SLUB and vmalloc from allocating in parallel across two
/// independent physical pools once boot advances.
struct KernelSlabProvider;

// SAFETY: KernelSlabProvider is a ZST; the invoked physical backends are
// each thread-safe according to their internal invariants.
unsafe impl Sync for KernelSlabProvider {}

impl SlabPageProvider for KernelSlabProvider {
}

/// Static provider instance ('static lifetime required by slab).
static KERNEL_SLAB_PROVIDER: KernelSlabProvider = KernelSlabProvider;

struct BootPageTableAllocator;

impl FrameAllocatorForWalk for BootPageTableAllocator {
    fn alloc_frame(&self, flags: AllocFlags) -> Result<Frame, AllocError> {
        BOOTSTRAP_BITMAP.alloc_frame(flags)
    }
}

fn install_extended_physmap(phys_end: PhysAddr) {
    let pt_alloc = BootPageTableAllocator;
    let active = read_cr3();
    #[cfg(target_os = "none")]
    let is_constant = super::high_half::constants();
    #[cfg(not(target_os = "none"))]
    let is_constant = |_| false;
    let result = unsafe { install_fresh_high_physmap(active, phys_end.as_u64(), &pt_alloc, is_constant) };
    if result.is_err() {
        crate::arch::x86_64::halt_cpu();
    }
    // SAFETY: rewriting CR3 with active PML4 forces a TLB flush after extension.
    unsafe {
        write_cr3(active);
    }
    crate::memory::core::layout::set_physmap_limit(phys_end.as_u64());
}

/// `is_constant`: this page of the kernel cannot be written here either. Otherwise the map of the memory would be a second
/// address, writable, for its code.
unsafe fn install_fresh_high_physmap<A: FrameAllocatorForWalk>(
    active_pml4: PhysAddr,
    phys_size: u64,
    alloc: &A,
    is_constant: impl Fn(u64) -> bool,
) -> Result<(), AllocError> {
    let pml4 = phys_to_table_mut(active_pml4);
    let mut offset = 0u64;
    let mut delayed_p4_256 = PhysAddr::new(0);
    let mut has_delayed_p4_256 = false;

    while offset < phys_size {
        let virt = crate::memory::core::layout::PHYS_MAP_BASE.as_u64() + offset;
        let p4_idx = crate::memory::core::VirtAddr::new(virt).p4_index();
        let pdpt_frame = alloc.alloc_frame(AllocFlags::ZEROED)?;
        let pdpt_phys = pdpt_frame.start_address();
        let pdpt = phys_to_table_mut(pdpt_phys);

        while offset < phys_size {
            let virt = crate::memory::core::layout::PHYS_MAP_BASE.as_u64() + offset;
            let vaddr = crate::memory::core::VirtAddr::new(virt);
            if vaddr.p4_index() != p4_idx {
                break;
            }

            let pd_frame = alloc.alloc_frame(AllocFlags::ZEROED)?;
            let pd_phys = pd_frame.start_address();
            pdpt[vaddr.p3_index()] = table_pointer_entry(pd_phys);
            let pd = phys_to_table_mut(pd_phys);

            while offset < phys_size {
                let virt = crate::memory::core::layout::PHYS_MAP_BASE.as_u64() + offset;
                let vaddr = crate::memory::core::VirtAddr::new(virt);
                if vaddr.p4_index() != p4_idx
                    || pdpt[vaddr.p3_index()].phys_addr().as_u64() != pd_phys.as_u64()
                {
                    break;
                }

                let remaining = phys_size - offset;
                let phys = PhysAddr::new(offset);
                if remaining >= HUGE_PAGE_SIZE as u64
                    && (virt & (HUGE_PAGE_SIZE as u64 - 1)) == 0
                    && phys.is_aligned(HUGE_PAGE_SIZE as u64)
                    && !(offset..offset + HUGE_PAGE_SIZE as u64).step_by(PAGE_SIZE).any(&is_constant)
                {
                    pd[vaddr.p2_index()] = PageTableEntry::from_page_flags(
                        Frame::containing(phys),
                        PageFlags::KERNEL_DATA | PageFlags::HUGE_PAGE,
                    );
                    offset = offset.saturating_add(HUGE_PAGE_SIZE as u64);
                } else {
                    let pt_frame = alloc.alloc_frame(AllocFlags::ZEROED)?;
                    let pt_phys = pt_frame.start_address();
                    pd[vaddr.p2_index()] = table_pointer_entry(pt_phys);
                    let pt = phys_to_table_mut(pt_phys);
                    while offset < phys_size {
                        let virt = crate::memory::core::layout::PHYS_MAP_BASE.as_u64() + offset;
                        let tail_vaddr = crate::memory::core::VirtAddr::new(virt);
                        if tail_vaddr.p4_index() != p4_idx
                            || tail_vaddr.p3_index() != vaddr.p3_index()
                            || tail_vaddr.p2_index() != vaddr.p2_index()
                        {
                            break;
                        }
                        let tail_phys = PhysAddr::new(offset);
                        let rights = if is_constant(offset) { PageFlags::KERNEL_CONSTANTS } else { PageFlags::KERNEL_DATA };
                        pt[tail_vaddr.p1_index()] =
                            PageTableEntry::from_page_flags(Frame::containing(tail_phys), rights);
                        offset = offset.saturating_add(PAGE_SIZE as u64);
                    }
                }
            }
        }

        if p4_idx == 256 {
            delayed_p4_256 = pdpt_phys;
            has_delayed_p4_256 = true;
        } else {
            pml4[p4_idx] = table_pointer_entry(pdpt_phys);
        }
    }

    if has_delayed_p4_256 {
        // Switch shared boot entry PML4[256] last: new high-half
        // tables already map active PML4 frame via PHYS_MAP_BASE.
        pml4[256] = table_pointer_entry(delayed_p4_256);
    }
    Ok(())
}

#[inline]
fn table_pointer_entry(phys: PhysAddr) -> PageTableEntry {
    PageTableEntry::from_raw(
        phys.as_u64() | PageTableEntry::FLAG_PRESENT | PageTableEntry::FLAG_WRITABLE,
    )
}

// ─────────────────────────────────────────────────────────────────────────────
// SYSTEM PHYSICAL BOUNDS
// ─────────────────────────────────────────────────────────────────────────────

/// Physical start address of identified RAM.
/// Reserved up to 1 MiB for legacy BIOS/ISA.
pub const PHYS_MEMORY_START: u64 = 0x0010_0000; // 1 MiB

// ── Physical kernel end (binary + boot stack) ─────────────────────────────────
/// Returns page-aligned physical address immediately following BSP boot stack.
///
/// **The kernel physically occupies** `PHYS_MEMORY_START .. kernel_physical_end()`.
/// None of these pages may be declared free to the bitmap/buddy.
///
/// Uses linker symbol `_exo_boot_stack_top` (defined in main.rs).
/// This symbol marks the end of `.boot_stack` section (highest memory
/// used by binary kernel + its bootstrap stack).
#[inline]
fn kernel_physical_end() -> u64 {
    extern "C" {
        static _exo_boot_stack_top: u8;
    }
    // &raw const does not dereference the pointer — no value access.
    // No unsafe needed: operation does not read memory.
    let top = crate::memory::VirtAddr::new(&raw const _exo_boot_stack_top as u64);
    let top = crate::memory::core::kernel_virt_to_phys(top).as_u64();
    // Round up to next page (keeps a safety margin).
    (top + PAGE_SIZE as u64 - 1) & !(PAGE_SIZE as u64 - 1)
}

// ─────────────────────────────────────────────────────────────────────────────
// MEMORY MAP REPORTED TO KERNEL
// ─────────────────────────────────────────────────────────────────────────────

/// Maximum number of memory regions in E820 map (covers real-world cases).
pub const MAX_MEMORY_REGIONS: usize = 256;

/// Memory region type (aligned with E820 / UEFI map).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemoryRegionType {
    /// Usable RAM.
    Usable,
    /// Reserved (firmware, BIOS, reserved DMA).
    Reserved,
    /// ACPI reclaimable (can be freed after ACPI parse).
    AcpiReclaimable,
    /// ACPI NVS (non-volatile storage — never free).
    AcpiNvs,
    /// Bad/defective (memory errors detected by firmware).
    Bad,
    /// Kernel image (loaded by bootloader).
    KernelImage,
}

/// Physical memory map region.
#[derive(Debug, Clone, Copy)]
pub struct MemoryRegion {
    pub base: u64,
    pub size: u64,
    pub region_type: MemoryRegionType,
}

impl MemoryRegion {
    #[inline]
    pub fn end(&self) -> u64 {
        self.base + self.size
    }

    #[inline]
    pub fn is_usable(&self) -> bool {
        matches!(self.region_type, MemoryRegionType::Usable)
    }
}

/// Static memory map (built at boot, immutable afterwards).
pub static mut MEMORY_MAP: [MemoryRegion; MAX_MEMORY_REGIONS] = [MemoryRegion {
    base: 0,
    size: 0,
    region_type: MemoryRegionType::Reserved,
}; MAX_MEMORY_REGIONS];

/// Number of valid regions in `MEMORY_MAP`.
pub static mut MEMORY_REGION_COUNT: usize = 0;

// ─────────────────────────────────────────────────────────────────────────────
// INIT FROM MULTIBOOT2
// ─────────────────────────────────────────────────────────────────────────────

/// Initializes the memory subsystem from a Multiboot2 structure.
///
/// Reads MmapEntry entries and invokes buddy allocator init phases.
///
/// # Safety
/// - Must be called EXACTLY ONCE from BSP, before SMP.
/// - `info.mmap_ptr` must point to a valid array of `info.mmap_count` MmapEntry.
/// - EmergencyPool must have been initialized before this call (RULE MEM-02).
pub unsafe fn init_memory_subsystem_multiboot2(info: &Multiboot2Info) {
    debug_assert!(info.mmap_count > 0, "Multiboot2 : mmap vide");
    debug_assert!(info.mmap_ptr != 0, "Multiboot2 : mmap_ptr nul");

    // SAFETY: mmap_ptr and mmap_count validated by multiboot2 parser.
    let entries =
        core::slice::from_raw_parts(info.mmap_ptr as *const MmapEntry, info.mmap_count as usize);
    let regions = entries.iter().map(|e| (e.base_addr, e.length, e820_type_to_region_type(e.entry_type)));
    // SAFETY: contract of this function.
    unsafe { init_from_regions(regions, super::multiboot2::get_multiboot2_module()) };
}

/// All the phases of the allocators, whoever has started the machine. `regions` gives an address, a size and a
/// type; `module` is what the boot loader has put in memory for the kernel.
///
/// # Safety
/// As for [`init_memory_subsystem_multiboot2`]: once, with the real map of the machine.
unsafe fn init_from_regions(regions: impl Iterator<Item = (u64, u64, MemoryRegionType)>, module: Option<(u64, u64)>) {
    const PAGE: u64 = PAGE_SIZE as u64;
    let kept = regions.filter_map(|(base, size, region_type)| {
        let end = base.saturating_add(size);
        let base = base.max(PHYS_MEMORY_START);
        (base < end).then(|| MemoryRegion { base, size: end - base, region_type })
    });
    // SAFETY: a single processor, and nobody reads the map yet.
    let map = unsafe { &mut *(&raw mut MEMORY_MAP) };
    let count = map.iter_mut().zip(kept).map(|(place, region)| *place = region).count();
    // SAFETY: as above.
    unsafe { MEMORY_REGION_COUNT = count };
    let map = &map[..count];

    let mut ram_end = align_down(map.iter().filter(|r| r.is_usable()).map(MemoryRegion::end).max().unwrap_or(0), PAGE);
    // What belongs to somebody already: all that is not usable, even where the firmware says both, the kernel,
    // the window of ExoPhoenix, and the module.
    let taken = |table: Option<(u64, u64)>| {
        let ssr = (ssr::SSR_BASE, ssr::SSR_BASE + ssr::SSR_SIZE as u64);
        let others = map.iter().filter(|r| !r.is_usable()).map(|r| (r.base, r.end()));
        others.chain([Some((0, kernel_physical_end())), Some(ssr), module, table].into_iter().flatten())
    };
    let each_free = |ram_end: u64, table: Option<(u64, u64)>, f: &mut dyn FnMut(u64, u64)| {
        for region in map.iter().filter(|r| r.is_usable()) {
            for_each_hole(region.base, region.end().min(ram_end), || taken(table), &mut *f);
        }
    };

    // The table of pages, and one bit per page for each zone, at the end of the highest place that is large
    // enough: the low memory is for the devices.
    let (table_size, size, place) = loop {
        let table_size = FrameDescriptorTable::size_for(ram_end);
        let size = align_up(table_size + ram_end / PAGE / 8 + 16, PAGE);
        let mut place = None;
        each_free(ram_end, None, &mut |start, end| {
            if end - start >= size && place.is_none_or(|(_, last)| end > last) {
                place = Some((end - size, end));
            }
        });
        if let Some(place) = place {
            break (table_size, size, place);
        }
        // A piece of memory is so far that the table would not fit: better without it than not at all.
        ram_end = align_down(ram_end / 2, PAGE);
        if ram_end == 0 {
            // No memory: nothing can be done, and nobody to tell.
            crate::arch::x86_64::halt_cpu();
        }
    };

    init_phase1_bitmap(PhysAddr::new(PHYS_MEMORY_START), PhysAddr::new(ram_end));
    each_free(ram_end, Some(place), &mut |start, end| init_phase2_free_region(PhysAddr::new(start), PhysAddr::new(end)));
    // The tables of the firmware can be after the memory, and the registers of devices up to 4 GiB.
    let is_read = |r: &&MemoryRegion| !matches!(r.region_type, MemoryRegionType::Reserved | MemoryRegionType::Bad);
    let seen_end = map.iter().filter(is_read).map(MemoryRegion::end).fold(ZONE_DMA32_END as u64, u64::max);
    install_extended_physmap(PhysAddr::new(align_up(seen_end, PAGE)));

    let table = crate::memory::core::phys_to_virt(PhysAddr::new(place.0)).as_u64() as *mut u8;
    // SAFETY: free memory, seen through the physical map, that `each_free` gives to nobody else.
    unsafe {
        core::ptr::write_bytes(table, 0, size as usize);
        FRAME_DESCRIPTORS.init(table.cast(), (ram_end / PAGE) as usize);
    }
    // Each zone starts at a multiple of its largest block, so that every block is aligned.
    let low_end = ram_end.min(ZONE_DMA32_END as u64);
    let mut bits = table.wrapping_add(table_size as usize).cast::<u64>();
    for (zone, start, end) in [(ZoneType::Dma32, 0, low_end), (ZoneType::Normal, low_end, ram_end)] {
        let words = ((end - start) / PAGE).div_ceil(64) as usize;
        if words != 0 {
            // SAFETY: inside the place taken above, `size` counts the bits of both zones.
            unsafe { BUDDY.init_zone(zone, PhysAddr::new(start), PhysAddr::new(end), bits, words) };
            bits = bits.wrapping_add(words);
        }
    }
    BUDDY.mark_initialized();
    // SAFETY: the zones are ready, and this memory is free.
    each_free(ram_end, Some(place), &mut |start, end| unsafe { init_phase2b_buddy_free_region(PhysAddr::new(start), PhysAddr::new(end)) });
    assert!(BUDDY.total_free_frames() > 0, "no free memory");

    // It uses the zones, and only falls back to the bitmap of the boot before they are ready.
    register_slab_page_provider(&KERNEL_SLAB_PROVIDER as *const dyn SlabPageProvider);
    init_phase3_slab_slub();
    const FIRST_NODE: u8 = 1;
    init_phase4_numa(FIRST_NODE);
}

/// Calls `f` with each part of `start..end` that no range of `taken` touches, in whole pages.
fn for_each_hole<I: Iterator<Item = (u64, u64)>>(start: u64, end: u64, taken: impl Fn() -> I, f: &mut dyn FnMut(u64, u64)) {
    const PAGE: u64 = PAGE_SIZE as u64;
    let (mut start, end) = (align_up(start, PAGE), align_down(end, PAGE));
    while start < end {
        // The first range that is not entirely behind.
        let next = taken().filter(|&(from, to)| from < to && to > start && from < end).min().unwrap_or((end, end));
        let free_end = align_down(next.0, PAGE).min(end);
        if start < free_end {
            f(start, free_end);
        }
        start = align_up(next.1.min(end), PAGE);
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// PRIVATE HELPERS
// ─────────────────────────────────────────────────────────────────────────────

/// Converts an E820 type (Multiboot2) to MemoryRegionType.
#[inline]
fn e820_type_to_region_type(e820_type: u32) -> MemoryRegionType {
    match e820_type {
        1 => MemoryRegionType::Usable,
        2 => MemoryRegionType::Reserved,
        3 => MemoryRegionType::AcpiReclaimable,
        4 => MemoryRegionType::AcpiNvs,
        5 => MemoryRegionType::Bad,
        _ => MemoryRegionType::Reserved,
    }
}

/// Rounds `n` up to alignment `align` (must be a power of 2).
#[inline]
const fn align_up(n: u64, align: u64) -> u64 {
    (n + align - 1) & !(align - 1)
}

/// Rounds `n` down to alignment `align` (must be a power of 2).
#[inline]
const fn align_down(n: u64, align: u64) -> u64 {
    n & !(align - 1)
}

// ─────────────────────────────────────────────────────────────────────────────
// INIT FROM EXO-BOOT (native UEFI)
// ─────────────────────────────────────────────────────────────────────────────

/// 64-bit magic of exo-boot BootInfo ("EXOOS_BO" in LE).
pub const EXOBOOT_BOOT_INFO_MAGIC: u64 = 0x4F42_5F53_4F4F_5845;

/// 32-bit magic passed in EAX → RDI by exo-boot before `kernel_main`.
/// Synchronized with exo-boot/src/kernel_loader/handoff.rs::EXOBOOT_MAGIC_U32.
pub const EXOBOOT_MAGIC_U32: u32 = 0x4F4F_5845;

// ── repr(C) shims to read exo-boot BootInfo ──────────────────────────────────

/// exo-boot memory region — repr(C) layout, 24 bytes.
/// Exact mirror of `exo-boot::memory::map::MemoryRegion`.
#[repr(C)]
#[derive(Clone, Copy)]
struct ExoMemRegion {
    base: u64,   // byte  0
    length: u64, // byte  8
    kind: u32,   // byte 16 (MemoryKind repr u32)
    _pad: u32,   // byte 20 (padding → total size 24)
}

/// Minimal header of exo-boot BootInfo.
/// Partial mirror of `exo-boot::kernel_loader::handoff::BootInfo` repr(C, align(4096)).
/// Only used fields are modeled; subsequent fields are ignored.
#[repr(C, align(4096))]
struct ExoBootInfo {
    magic: u64,                          // offset   0
    version: u32,                        // offset   8
    memory_region_count: u32,            // offset  12
    memory_regions: [ExoMemRegion; 256], // offset 16, 256 × 24 = 6144 bytes
    // FramebufferInfo (40 bytes, offset 6160)
    fb_phys_addr: u64,  // offset 6160
    fb_width: u32,      // offset 6168
    fb_height: u32,     // offset 6172
    fb_stride: u32,     // offset 6176
    fb_bpp: u32,        // offset 6180
    fb_format: u32,     // offset 6184 (PixelFormat repr u32)
    _fb_pad: u32,       // offset 6188 (align u64)
    fb_size_bytes: u64, // offset 6192
    acpi_rsdp: u64,     // offset 6200
    entropy: [u8; 64],  // offset 6208
    kernel_physical_base: u64, // offset 6272
    kernel_entry_offset: u64,  // offset 6280
    kernel_elf_phys: u64,      // offset 6288
    kernel_elf_size: u64,      // offset 6296
    boot_flags: u64,           // offset 6304
    boot_tsc: u64,             // offset 6312
    exofs_root_phys: u64,      // offset 6320
    exofs_root_lba: u64,       // offset 6328
    exofs_root_sectors: u64,   // offset 6336
    exofs_data_phys: u64,      // offset 6344
    exofs_data_lba: u64,       // offset 6352
    exofs_data_sectors: u64,   // offset 6360
    disk_guid: [u8; 16],       // offset 6368
    boot_partition_guid: [u8; 16], // offset 6384
    boot_from_usb: u8,         // offset 6400
    _pad_v2: [u8; 7],          // offset 6401
    nvme_controller_phys: u64, // offset 6408
    ahci_controller_phys: u64, // offset 6416
    system_key: [u8; 32],      // offset 6424
    security_version: u64,     // offset 6456
    has_disk_key: u64,         // offset 6464
    disk_key: [u8; 32],        // offset 6472
}

/// The random numbers that exo-boot has collected, for the place of the kernel.
///
/// # Safety
/// `boot_info_phys` must be the address of a valid, mapped exo-boot BootInfo.
pub unsafe fn exoboot_random(boot_info_phys: u64) -> u64 {
    // SAFETY: caller's contract.
    let boot_info = unsafe { &*(boot_info_phys as *const ExoBootInfo) };
    boot_info.entropy.as_chunks().0.iter().fold(0, |all, part| all ^ u64::from_le_bytes(*part))
}

/// Gives them to the random generator, then erases them: they also tell where the kernel is.
///
/// # Safety
/// As for [`exoboot_random`], and nobody else uses the structure.
pub unsafe fn take_exoboot_random(boot_info_phys: u64) {
    // SAFETY: caller's contract.
    let entropy = unsafe { &mut (*(boot_info_phys as *mut ExoBootInfo)).entropy };
    crate::security::crypto::rng_mix(entropy);
    // SAFETY: a valid reference.
    unsafe { core::ptr::write_volatile(entropy, [0; 64]) };
}

/// Takes the key of an encrypted root disk, and leaves nothing of it there.
///
/// # Safety
/// As for [`take_exoboot_random`].
pub unsafe fn take_exoboot_disk_key(boot_info_phys: u64) {
    // SAFETY: caller's contract.
    let boot_info = unsafe { &mut *(boot_info_phys as *mut ExoBootInfo) };
    if boot_info.has_disk_key == 1 {
        crate::fs::exofs_hal::encrypted_disk::keep_key(boot_info.disk_key);
    }
    boot_info.has_disk_key = 0;
    exo_fscrypt::wipe(&mut boot_info.disk_key);
}

/// Key and security version for the programs of the system (`security::integrity_check::system_files`).
///
/// # Safety
/// `boot_info_phys` must be the address of a valid, mapped exo-boot BootInfo.
pub unsafe fn exoboot_system_key(boot_info_phys: u64) -> ([u8; 32], u64) {
    // SAFETY: caller's contract.
    let boot_info = unsafe { &*(boot_info_phys as *const ExoBootInfo) };
    (boot_info.system_key, boot_info.security_version)
}

/// Root volume that exo-boot has put in memory, because the machine started from a USB stick: first
/// and last address. Already excluded from the usable memory.
///
/// # Safety
/// As for [`exoboot_system_key`].
pub unsafe fn exoboot_root_in_memory(boot_info_phys: u64) -> Option<(u64, u64)> {
    const SECTOR: u64 = 512;
    // SAFETY: caller's contract.
    let boot_info = unsafe { &*(boot_info_phys as *const ExoBootInfo) };
    let size = boot_info.exofs_root_sectors.checked_mul(SECTOR).filter(|&size| size != 0)?;
    let end = boot_info.exofs_root_phys.checked_add(size)?;
    (boot_info.boot_from_usb == 1 && boot_info.exofs_root_phys != 0).then_some((boot_info.exofs_root_phys, end))
}

/// Converts exo-boot `MemoryKind` (repr u32) to kernel `MemoryRegionType`.
#[inline]
fn exo_kind_to_region_type(kind: u32) -> MemoryRegionType {
    match kind {
        1 => MemoryRegionType::Usable,          // Usable
        2 | 3 => MemoryRegionType::KernelImage, // KernelCode / KernelData
        4 => MemoryRegionType::Usable,          // BootloaderReclaimable → to kernel
        5 => MemoryRegionType::Reserved,        // PageTables (until kernel re-init)
        6 => MemoryRegionType::AcpiReclaimable, // AcpiReclaimable
        7 => MemoryRegionType::AcpiNvs,         // AcpiNvs
        8 => MemoryRegionType::Reserved,        // Reserved
        9 => MemoryRegionType::Reserved,        // Framebuffer
        10 => MemoryRegionType::Reserved,       // Mmio
        _ => MemoryRegionType::Reserved,        // Unknown / others
    }
}

/// Initializes the memory subsystem from BootInfo provided by exo-boot.
///
/// `boot_info_phys` is the value passed by exo-boot in `mb2_info` (RSI of
/// `kernel_main`), namely the identity-mapped physical address of BootInfo.
///
/// # Safety
/// - `boot_info_phys` must point to a valid, 4096-aligned exo-boot BootInfo.
/// - EmergencyPool must have been initialized beforehand (RULE MEM-02).
/// - Unique call from BSP, before SMP.
pub unsafe fn init_memory_subsystem_exoboot(boot_info_phys: u64) {
    debug_assert!(boot_info_phys != 0, "exo-boot: adresse BootInfo nulle");

    // SAFETY: boot_info_phys is identity-mapped (0–4 GiB, covered by exo-boot tables).
    let bi = &*(boot_info_phys as *const ExoBootInfo);

    // Validate magic before any additional access
    if bi.magic != EXOBOOT_BOOT_INFO_MAGIC {
        crate::arch::x86_64::halt_cpu();
    }

    let count = (bi.memory_region_count as usize).min(bi.memory_regions.len());
    let regions = bi.memory_regions[..count].iter().map(|r| (r.base, r.length, exo_kind_to_region_type(r.kind)));
    // SAFETY: contract of this function.
    unsafe { init_from_regions(regions, None) };
}

#[cfg(test)]
mod tests {
    use super::for_each_hole;
    extern crate std;
    use std::vec::Vec;

    fn holes(start: u64, end: u64, taken: &[(u64, u64)]) -> Vec<(u64, u64)> {
        let mut found = Vec::new();
        for_each_hole(start, end, || taken.iter().copied(), &mut |from, to| found.push((from, to)));
        found
    }

    #[test]
    fn what_is_taken_is_never_given() {
        const P: u64 = 4096;
        assert_eq!(holes(0, 10 * P, &[]), [(0, 10 * P)]);
        assert_eq!(holes(100, 10 * P - 1, &[]), [(P, 9 * P)], "only whole pages");
        // In any order, one inside the other, and with a part of a page.
        let taken = [(6 * P, 7 * P), (2 * P + 8, 3 * P + 8), (P, 5 * P), (4 * P, 4 * P)];
        assert_eq!(holes(0, 10 * P, &taken), [(0, P), (5 * P, 6 * P), (7 * P, 10 * P)]);
        assert_eq!(holes(0, 4 * P, &[(2 * P + 1, 2 * P + 2)]), [(0, 2 * P), (3 * P, 4 * P)]);
        // Before, after, and all of it.
        assert_eq!(holes(4 * P, 8 * P, &[(0, 4 * P), (8 * P, 9 * P)]), [(4 * P, 8 * P)]);
        assert_eq!(holes(4 * P, 8 * P, &[(3 * P, u64::MAX)]), []);
    }
}
