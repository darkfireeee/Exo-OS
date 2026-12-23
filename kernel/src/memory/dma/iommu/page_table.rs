// kernel/src/memory/dma/iommu/page_table.rs
//
// Intel VT-d Second-Level Page Tables (SLPT) — Intel VT-d Spec Rev 3.4 §9.6.
// Supports both 3-level (39-bit AGAW, AW=1) and 4-level (48-bit AGAW, AW=2)
// paging hierarchies, strict R/W permission encoding, conditional ECAP.SC
// Snoop Control gating, and non-coherent cache-line flushing hooks (ECAP.C=0).
//
// LAYER 0 — kernel memory subsystem internal only.

use core::sync::atomic::{compiler_fence, Ordering};

use crate::memory::core::address::phys_to_virt;
use crate::memory::core::constants::PAGE_SIZE;
use crate::memory::core::types::{AllocFlags, Frame, PhysAddr};
use crate::memory::dma::core::types::{DmaError, IovaAddr};

// ─────────────────────────────────────────────────────────────────────────────
// IOMMU SECOND-LEVEL PAGE TABLE ENTRY (Intel VT-d Spec Rev 3.4 §9.6 Table 9-8)
// ─────────────────────────────────────────────────────────────────────────────

/// Supported SLPT depth for 39-bit AGAW (`AW = 1`, QEMU `intel-iommu` default).
pub const SLPT_LEVELS_39BIT: u8 = 3;
/// Supported SLPT depth for 48-bit AGAW (`AW = 2`).
pub const SLPT_LEVELS_48BIT: u8 = 4;

/// Flags of an Intel VT-d Second-Level Paging Entry (64-bit).
///
/// Per Intel VT-d Architecture Specification Rev 3.4 §9.6:
/// - Bit 0 (`R`): Read permission (device reads from memory).
/// - Bit 1 (`W`): Write permission (device writes to memory).
/// - Bit 2 (`X`): Reserved = 0 on standard Second-Level Page Tables.
/// - Bit 7 (`PS`): Page Size (superpage, valid at L3/L2 only; reserved = 0 at L1/L4).
/// - Bit 8 (`A`): Accessed (hardware).
/// - Bit 9 (`D`): Dirty (hardware).
/// - Bit 11 (`SNP`): Snoop Behavior (leaf only, valid ONLY when `ECAP.SC == 1`).
///
/// An entry is Present iff `(R | W) != 0`.
pub mod iommu_entry_flags {
    /// Read allowed (Bit 0 — `R`).
    pub const READ: u64 = 1 << 0;
    /// Write allowed (Bit 1 — `W`).
    pub const WRITE: u64 = 1 << 1;
    /// Presence mask: any SLPT entry with `R == 1` or `W == 1` is present.
    pub const PRESENT_MASK: u64 = READ | WRITE;
    /// Superpage (Bit 7 — `PS`, 2 MiB at L2 / 1 GiB at L3).
    pub const HUGE: u64 = 1 << 7;
    /// Accessed (Bit 8 — hardware).
    pub const ACCESSED: u64 = 1 << 8;
    /// Dirty (Bit 9 — hardware).
    pub const DIRTY: u64 = 1 << 9;
    /// Snoop Control (Bit 11 — `DMA_PTE_SNP`, leaf only when `ECAP.SC == 1`).
    pub const SNOOP: u64 = 1 << 11;
    /// Physical frame address mask (bits `[51:12]`, 4 KiB-aligned).
    pub const PHYS_MASK: u64 = 0x000F_FFFF_FFFF_F000;
}

/// Converts a VT-d ContextEntry `AW` field (`1` = 39-bit, `2` = 48-bit) to SLPT levels.
#[inline]
pub const fn slpt_levels_for_aw(aw: u8) -> Option<u8> {
    match aw {
        1 => Some(SLPT_LEVELS_39BIT),
        2 => Some(SLPT_LEVELS_48BIT),
        _ => None,
    }
}

/// Exclusive upper IOVA limit for a given SLPT depth (`3` -> 512 GiB, `4` -> 256 TiB).
#[inline]
pub const fn max_iova_exclusive_for_levels(levels: u8) -> Option<u64> {
    match levels {
        SLPT_LEVELS_39BIT => Some(1u64 << 39),
        SLPT_LEVELS_48BIT => Some(1u64 << 48),
        _ => None,
    }
}

/// An Intel VT-d Second-Level Page Table entry (64 bits).
#[repr(transparent)]
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct IommuEntry(u64);

impl IommuEntry {
    pub const EMPTY: Self = IommuEntry(0);

    #[inline]
    pub const fn from_raw(raw: u64) -> Self {
        IommuEntry(raw)
    }

    #[inline]
    pub const fn is_present(self) -> bool {
        (self.0 & iommu_entry_flags::PRESENT_MASK) != 0
    }

    #[inline]
    pub const fn is_readable(self) -> bool {
        (self.0 & iommu_entry_flags::READ) != 0
    }

    #[inline]
    pub const fn is_writable(self) -> bool {
        (self.0 & iommu_entry_flags::WRITE) != 0
    }

    #[inline]
    pub const fn is_snoop(self) -> bool {
        (self.0 & iommu_entry_flags::SNOOP) != 0
    }

    #[inline]
    pub const fn is_huge(self) -> bool {
        (self.0 & iommu_entry_flags::HUGE) != 0
    }

    #[inline]
    pub const fn phys(self) -> PhysAddr {
        PhysAddr::new(self.0 & iommu_entry_flags::PHYS_MASK)
    }

    /// Constructs a non-leaf directory entry pointing to a lower-level SLPT.
    ///
    /// Sets `R | W` (`0b11`) so child leaf permissions are not masked, leaves bit 2
    /// (`X`/reserved) and bit 11 (`SNP`, leaf-only) cleared per VT-d Spec §9.6.
    #[inline]
    pub const fn table_entry(phys: PhysAddr) -> Self {
        IommuEntry(
            (phys.as_u64() & iommu_entry_flags::PHYS_MASK)
                | iommu_entry_flags::READ
                | iommu_entry_flags::WRITE,
        )
    }

    /// Constructs a 4 KiB SLPT leaf entry with explicit `snoop` control (`ECAP.SC`).
    ///
    /// Returns `Self::EMPTY` when neither `read` nor `write` is granted.
    #[inline]
    pub const fn leaf_entry_with_snoop(
        phys: PhysAddr,
        read: bool,
        write: bool,
        snoop: bool,
    ) -> Self {
        if !read && !write {
            return Self::EMPTY;
        }
        let mut flags = 0u64;
        if read {
            flags |= iommu_entry_flags::READ;
        }
        if write {
            flags |= iommu_entry_flags::WRITE;
        }
        if snoop {
            flags |= iommu_entry_flags::SNOOP;
        }
        IommuEntry((phys.as_u64() & iommu_entry_flags::PHYS_MASK) | flags)
    }

    /// Constructs a 4 KiB SLPT leaf entry with `SNOOP = 0` (safe when `ECAP.SC == 0`).
    #[inline]
    pub const fn leaf_entry(phys: PhysAddr, read: bool, write: bool) -> Self {
        Self::leaf_entry_with_snoop(phys, read, write, false)
    }

    #[inline]
    pub const fn raw(self) -> u64 {
        self.0
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// IOMMU PAGE TABLE (512 ENTRIES, 4 KiB)
// ─────────────────────────────────────────────────────────────────────────────

/// An IOMMU Second-Level Page Table (4096 bytes, 512 64-bit entries).
#[repr(C, align(4096))]
pub struct IommuPageTable {
    entries: [IommuEntry; 512],
}

impl IommuPageTable {
    pub const fn new_zeroed() -> Self {
        Self {
            entries: [IommuEntry::EMPTY; 512],
        }
    }

    /// Returns the physical address of this table via the physmap.
    pub fn phys_addr(&self) -> PhysAddr {
        use crate::memory::core::address::virt_to_phys_physmap;
        let virt = crate::memory::core::types::VirtAddr::new(self as *const _ as u64);
        virt_to_phys_physmap(virt)
    }

    /// IOMMU index of IOVA at level `level` (0=L1, 1=L2, 2=L3, 3=L4).
    #[inline]
    pub const fn index(iova: IovaAddr, level: u8) -> usize {
        ((iova.as_u64() >> (12 + (level as u64) * 9)) & 0x1FF) as usize
    }

    /// Returns the entry at index `idx`.
    #[inline]
    pub fn entry(&self, idx: usize) -> IommuEntry {
        // SAFETY: caller ensures `idx < 512` (index() masks with 0x1FF).
        unsafe { core::ptr::read_volatile(&self.entries[idx]) }
    }

    /// Writes the entry at index `idx` atomically (volatile store).
    #[inline]
    pub fn set_entry(&mut self, idx: usize, entry: IommuEntry) {
        // SAFETY: caller ensures `idx < 512` inside this mutable 4 KiB page table.
        unsafe {
            core::ptr::write_volatile(&mut self.entries[idx], entry);
        }
    }

    /// Returns a raw pointer to entry `idx` (used for cache-line flushing when `ECAP.C == 0`).
    #[inline]
    pub fn entry_ptr(&self, idx: usize) -> *const u8 {
        &self.entries[idx] as *const IommuEntry as *const u8
    }

    /// Zeroes the entire 4 KiB table.
    pub fn zero(&mut self) {
        // SAFETY: `self.entries` is a contiguous 512-element array of POD `IommuEntry`.
        unsafe {
            core::ptr::write_bytes(self.entries.as_mut_ptr(), 0, 512);
        }
        compiler_fence(Ordering::SeqCst);
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// IOMMU FRAME ALLOCATOR & WALK RESULT
// ─────────────────────────────────────────────────────────────────────────────

/// Frame allocator trait for IOMMU page-table pages (dependency inversion).
pub trait IommuFrameAlloc {
    fn alloc_table(&mut self) -> Option<PhysAddr>;
    fn free_table(&mut self, phys: PhysAddr);
}

/// Kernel buddy-backed SLPT frame allocator.
pub struct BuddyIommuFrameAlloc;

impl IommuFrameAlloc for BuddyIommuFrameAlloc {
    fn alloc_table(&mut self) -> Option<PhysAddr> {
        crate::memory::physical::allocator::buddy::alloc_page(AllocFlags::ZEROED)
            .ok()
            .map(|frame| frame.start_address())
    }

    fn free_table(&mut self, phys: PhysAddr) {
        if phys.as_u64() != 0 && (phys.as_u64() & (PAGE_SIZE as u64 - 1)) == 0 {
            let _ = crate::memory::physical::allocator::buddy::free_page(Frame::containing(phys));
        }
    }
}

/// Result of an IOMMU SLPT walk.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum IommuWalkResult {
    /// Leaf mapping found with effective hardware permissions.
    Leaf {
        phys: PhysAddr,
        read: bool,
        write: bool,
        snoop: bool,
        huge: bool,
    },
    /// Address not mapped (or out of AGAW bounds).
    NotMapped,
    /// Allocation error during mapping.
    AllocError,
}

// ─────────────────────────────────────────────────────────────────────────────
// GENERIC MULTI-LEVEL SLPT OPERATIONS (3-LEVEL AW=1 & 4-LEVEL AW=2)
// ─────────────────────────────────────────────────────────────────────────────

#[inline]
fn validate_slpt_args(levels: u8, iova: IovaAddr, phys: PhysAddr) -> Result<(), DmaError> {
    let max_iova = max_iova_exclusive_for_levels(levels).ok_or(DmaError::InvalidParams)?;
    if (iova.as_u64() & (PAGE_SIZE as u64 - 1)) != 0
        || (phys.as_u64() & (PAGE_SIZE as u64 - 1)) != 0
        || iova.as_u64() >= max_iova
        || (phys.as_u64() & !iommu_entry_flags::PHYS_MASK) != 0
    {
        return Err(DmaError::InvalidParams);
    }
    Ok(())
}

/// Maps a 4 KiB page (`iova -> phys`) into a `levels`-deep SLPT (`3` or `4`)
/// using custom `phys_to_table` translation and `flush_cache` coherency hook.
///
/// # Safety
/// `root` must be a valid, 4 KiB-aligned SLPT root accessible via `phys_to_table`,
/// and callers must serialize concurrent mutations to the same SLPT tree.
pub unsafe fn iommu_map_levels_with<A, T, F>(
    root: PhysAddr,
    levels: u8,
    iova: IovaAddr,
    phys: PhysAddr,
    read: bool,
    write: bool,
    snoop: bool,
    alloc: &mut A,
    phys_to_table: T,
    mut flush_cache: F,
) -> Result<(), DmaError>
where
    A: IommuFrameAlloc,
    T: Fn(PhysAddr) -> *mut IommuPageTable,
    F: FnMut(*const u8, usize),
{
    if root.as_u64() == 0 || (!read && !write) {
        return Err(DmaError::InvalidParams);
    }
    validate_slpt_args(levels, iova, phys)?;

    let mut table_phys = root;
    let mut level = levels - 1;
    while level > 0 {
        // SAFETY: `table_phys` is either the caller-validated `root` or a present child SLPT frame.
        let table = unsafe { &mut *phys_to_table(table_phys) };
        let idx = IommuPageTable::index(iova, level);
        let entry = table.entry(idx);
        table_phys = if entry.is_present() {
            if entry.is_huge() {
                return Err(DmaError::InvalidParams);
            }
            entry.phys()
        } else {
            let child_phys = alloc.alloc_table().ok_or(DmaError::OutOfMemory)?;
            // SAFETY: freshly allocated 4 KiB SLPT frame translated by `phys_to_table`.
            let child = unsafe { &mut *phys_to_table(child_phys) };
            child.zero();
            flush_cache(child as *const IommuPageTable as *const u8, PAGE_SIZE);
            table.set_entry(idx, IommuEntry::table_entry(child_phys));
            compiler_fence(Ordering::SeqCst);
            flush_cache(table.entry_ptr(idx), core::mem::size_of::<IommuEntry>());
            child_phys
        };
        level -= 1;
    }

    // SAFETY: `table_phys` is the L1 SLPT frame reached after descending `levels - 1` levels.
    let l1 = unsafe { &mut *phys_to_table(table_phys) };
    let l1_idx = IommuPageTable::index(iova, 0);
    l1.set_entry(
        l1_idx,
        IommuEntry::leaf_entry_with_snoop(phys, read, write, snoop),
    );
    compiler_fence(Ordering::SeqCst);
    flush_cache(l1.entry_ptr(l1_idx), core::mem::size_of::<IommuEntry>());
    Ok(())
}

/// Unmaps a 4 KiB page at `iova` from a `levels`-deep SLPT (`3` or `4`).
///
/// # Safety
/// `root` must be a valid SLPT root accessible via `phys_to_table`, and callers
/// must issue IOTLB invalidation before reusing the unmapped physical frame.
pub unsafe fn iommu_unmap_levels_with<T, F>(
    root: PhysAddr,
    levels: u8,
    iova: IovaAddr,
    phys_to_table: T,
    mut flush_cache: F,
) -> Result<(), DmaError>
where
    T: Fn(PhysAddr) -> *mut IommuPageTable,
    F: FnMut(*const u8, usize),
{
    let max_iova = max_iova_exclusive_for_levels(levels).ok_or(DmaError::InvalidParams)?;
    if root.as_u64() == 0
        || (iova.as_u64() & (PAGE_SIZE as u64 - 1)) != 0
        || iova.as_u64() >= max_iova
    {
        return Err(DmaError::InvalidParams);
    }

    let mut table_phys = root;
    let mut level = levels - 1;
    while level > 0 {
        // SAFETY: `table_phys` is a valid SLPT frame reached from `root`.
        let table = unsafe { &*phys_to_table(table_phys) };
        let entry = table.entry(IommuPageTable::index(iova, level));
        if !entry.is_present() || entry.is_huge() {
            return Err(DmaError::InvalidParams);
        }
        table_phys = entry.phys();
        level -= 1;
    }

    // SAFETY: `table_phys` is the L1 SLPT frame reached from `root`.
    let l1 = unsafe { &mut *phys_to_table(table_phys) };
    let l1_idx = IommuPageTable::index(iova, 0);
    if !l1.entry(l1_idx).is_present() {
        return Err(DmaError::InvalidParams);
    }
    l1.set_entry(l1_idx, IommuEntry::EMPTY);
    compiler_fence(Ordering::SeqCst);
    flush_cache(l1.entry_ptr(l1_idx), core::mem::size_of::<IommuEntry>());
    Ok(())
}

/// Walks a `levels`-deep SLPT (`3` or `4`) read-only and computes the effective
/// logical-AND permissions across every visited level per Intel VT-d Spec §9.6.
///
/// # Safety
/// `root` must point to a valid SLPT root accessible via `phys_to_table`.
pub unsafe fn iommu_walk_levels_with<T>(
    root: PhysAddr,
    levels: u8,
    iova: IovaAddr,
    phys_to_table: T,
) -> IommuWalkResult
where
    T: Fn(PhysAddr) -> *mut IommuPageTable,
{
    let Some(max_iova) = max_iova_exclusive_for_levels(levels) else {
        return IommuWalkResult::NotMapped;
    };
    if root.as_u64() == 0 || iova.as_u64() >= max_iova {
        return IommuWalkResult::NotMapped;
    }

    let mut table_phys = root;
    let mut eff_read = true;
    let mut eff_write = true;
    let mut level = levels - 1;

    loop {
        // SAFETY: `table_phys` is a valid SLPT frame reached from `root`.
        let table = unsafe { &*phys_to_table(table_phys) };
        let entry = table.entry(IommuPageTable::index(iova, level));
        if !entry.is_present() {
            return IommuWalkResult::NotMapped;
        }
        eff_read &= entry.is_readable();
        eff_write &= entry.is_writable();
        if !eff_read && !eff_write {
            return IommuWalkResult::NotMapped;
        }
        if level == 0 {
            return IommuWalkResult::Leaf {
                phys: entry.phys(),
                read: eff_read,
                write: eff_write,
                snoop: entry.is_snoop(),
                huge: false,
            };
        }
        if entry.is_huge() && (level == 1 || level == 2) {
            return IommuWalkResult::Leaf {
                phys: entry.phys(),
                read: eff_read,
                write: eff_write,
                snoop: entry.is_snoop(),
                huge: true,
            };
        }
        table_phys = entry.phys();
        level -= 1;
    }
}

/// Recursively frees all intermediate page-table frames beneath `table_phys` (and
/// `table_phys` itself). Does NOT free data frames referenced by L1 leaf entries.
///
/// # Safety
/// Caller must have detached all devices from this SLPT and flushed Context + IOTLB.
pub unsafe fn iommu_free_tree_levels_with<A, T>(
    table_phys: PhysAddr,
    level: u8,
    alloc: &mut A,
    phys_to_table: &T,
) where
    A: IommuFrameAlloc,
    T: Fn(PhysAddr) -> *mut IommuPageTable,
{
    if table_phys.as_u64() == 0 {
        return;
    }
    if level > 0 {
        for idx in 0..512 {
            // SAFETY: `table_phys` is a live SLPT frame until freed at the end of this function.
            let entry = unsafe { (&*phys_to_table(table_phys)).entry(idx) };
            if entry.is_present() && !entry.is_huge() {
                // SAFETY: `entry.phys()` is a child SLPT frame at `level - 1`.
                unsafe {
                    iommu_free_tree_levels_with(entry.phys(), level - 1, alloc, phys_to_table);
                }
            }
        }
    }
    alloc.free_table(table_phys);
}

// ─────────────────────────────────────────────────────────────────────────────
// BARE-METAL PHYSMAP WRAPPERS
// ─────────────────────────────────────────────────────────────────────────────

#[inline]
fn physmap_to_table(phys: PhysAddr) -> *mut IommuPageTable {
    phys_to_virt(phys).as_u64() as *mut IommuPageTable
}

/// Maps a 4 KiB page (`iova -> phys`) into a `levels`-deep SLPT in the kernel physmap,
/// automatically flushing cache lines when `INTEL_VTD` reports `ECAP.C == 0`.
///
/// # Safety
/// `root` must point to a valid 4 KiB-aligned SLPT root mapped in the kernel physmap.
pub unsafe fn iommu_map_levels<A: IommuFrameAlloc>(
    root: PhysAddr,
    levels: u8,
    iova: IovaAddr,
    phys: PhysAddr,
    read: bool,
    write: bool,
    snoop: bool,
    alloc: &mut A,
) -> Result<(), DmaError> {
    // SAFETY: forwarded to generic SLPT mapper with physmap translation and VT-d clflush hook.
    unsafe {
        iommu_map_levels_with(
            root,
            levels,
            iova,
            phys,
            read,
            write,
            snoop,
            alloc,
            physmap_to_table,
            super::intel_vtd::vtd_clflush_if_incoherent,
        )
    }
}

/// Unmaps a 4 KiB page (`iova`) from a `levels`-deep SLPT in the kernel physmap,
/// automatically flushing the cleared PTE cache line when `ECAP.C == 0`.
///
/// # Safety
/// `root` must point to a valid 4 KiB-aligned SLPT root mapped in the kernel physmap.
pub unsafe fn iommu_unmap_levels(
    root: PhysAddr,
    levels: u8,
    iova: IovaAddr,
) -> Result<(), DmaError> {
    // SAFETY: forwarded to generic SLPT unmapper with physmap translation and VT-d clflush hook.
    unsafe {
        iommu_unmap_levels_with(
            root,
            levels,
            iova,
            physmap_to_table,
            super::intel_vtd::vtd_clflush_if_incoherent,
        )
    }
}

/// Walks a `levels`-deep SLPT in the kernel physmap read-only.
///
/// # Safety
/// `root` must point to a valid SLPT root mapped in the kernel physmap.
pub unsafe fn iommu_walk_levels(root: PhysAddr, levels: u8, iova: IovaAddr) -> IommuWalkResult {
    // SAFETY: forwarded to generic SLPT walker with physmap translation.
    unsafe { iommu_walk_levels_with(root, levels, iova, physmap_to_table) }
}

/// Frees a `levels`-deep SLPT hierarchy in the kernel physmap.
///
/// # Safety
/// No device may still reference `root`; Context + IOTLB must already be invalidated.
pub unsafe fn iommu_free_tree_levels<A: IommuFrameAlloc>(
    root: PhysAddr,
    levels: u8,
    alloc: &mut A,
) {
    if levels == 0 {
        return;
    }
    // SAFETY: forwarded to recursive tree freer with physmap translation.
    unsafe {
        iommu_free_tree_levels_with(root, levels - 1, alloc, &physmap_to_table);
    }
}

/// Configures a 4-level IOVA → PhysAddr mapping (compatibility wrapper, `snoop = false`).
///
/// # Safety
/// `root` must point to a valid 4-level IOMMU page table mapped in the physmap.
pub unsafe fn iommu_map<A: IommuFrameAlloc>(
    root: PhysAddr,
    iova: IovaAddr,
    phys: PhysAddr,
    read: bool,
    write: bool,
    alloc: &mut A,
) -> Result<(), DmaError> {
    // SAFETY: delegates to 4-level physmap mapper.
    unsafe {
        iommu_map_levels(
            root,
            SLPT_LEVELS_48BIT,
            iova,
            phys,
            read,
            write,
            false,
            alloc,
        )
    }
}

/// Removes an IOVA mapping from a 4-level table (compatibility wrapper).
///
/// # Safety
/// `root` must point to a valid 4-level IOMMU page table mapped in the physmap.
pub unsafe fn iommu_unmap(root: PhysAddr, iova: IovaAddr) -> Result<(), DmaError> {
    // SAFETY: delegates to 4-level physmap unmapper.
    unsafe { iommu_unmap_levels(root, SLPT_LEVELS_48BIT, iova) }
}

/// Walks a 4-level table read-only for `iova` (compatibility wrapper).
///
/// # Safety
/// `root` must point to a valid 4-level IOMMU page table mapped in the physmap.
pub unsafe fn iommu_walk(root: PhysAddr, iova: IovaAddr) -> IommuWalkResult {
    // SAFETY: delegates to 4-level physmap walker.
    unsafe { iommu_walk_levels(root, SLPT_LEVELS_48BIT, iova) }
}

#[cfg(test)]
mod slpt_spec_tests {
    extern crate std;
    use super::*;
    use std::boxed::Box;
    use std::vec::Vec;

    struct HostSlptAlloc {
        tables: Vec<*mut IommuPageTable>,
        freed: usize,
    }

    impl HostSlptAlloc {
        fn new() -> Self {
            Self {
                tables: Vec::new(),
                freed: 0,
            }
        }
    }

    impl IommuFrameAlloc for HostSlptAlloc {
        fn alloc_table(&mut self) -> Option<PhysAddr> {
            let boxed = Box::new(IommuPageTable::new_zeroed());
            let ptr = Box::into_raw(boxed);
            self.tables.push(ptr);
            Some(PhysAddr::new(ptr as u64))
        }

        fn free_table(&mut self, phys: PhysAddr) {
            let ptr = phys.as_u64() as *mut IommuPageTable;
            if let Some(pos) = self.tables.iter().position(|&p| p == ptr) {
                self.tables.swap_remove(pos);
                // SAFETY: `ptr` was created by `Box::into_raw` in `alloc_table` and removed once.
                let _ = unsafe { Box::from_raw(ptr) };
                self.freed += 1;
            }
        }
    }

    impl Drop for HostSlptAlloc {
        fn drop(&mut self) {
            for ptr in self.tables.drain(..) {
                // SAFETY: cleans up any remaining host test tables allocated via `Box::into_raw`.
                let _ = unsafe { Box::from_raw(ptr) };
            }
        }
    }

    fn host_phys_to_table(phys: PhysAddr) -> *mut IommuPageTable {
        phys.as_u64() as *mut IommuPageTable
    }

    #[test]
    fn vtd_slpt_entry_flags_match_intel_spec_rev34() {
        let p = PhysAddr::new(0x0023_4000);

        // Read-only leaf: bit 0 = 1, bit 1 = 0, bit 2 = 0 (reserved!), bit 11 = 0 when SC=0.
        let ro = IommuEntry::leaf_entry_with_snoop(p, true, false, false);
        assert!(ro.is_present());
        assert!(ro.is_readable());
        assert!(!ro.is_writable());
        assert!(!ro.is_snoop());
        assert_eq!(ro.raw() & 0xFFF, 0b001);
        assert_eq!(ro.raw() & (1 << 2), 0, "VT-d SLPT bit 2 MUST remain 0");
        assert_eq!(ro.phys(), p);

        // Write-only leaf: bit 0 = 0, bit 1 = 1, bit 2 = 0, bit 11 = 0.
        let wo = IommuEntry::leaf_entry_with_snoop(p, false, true, false);
        assert!(wo.is_present());
        assert!(!wo.is_readable());
        assert!(wo.is_writable());
        assert_eq!(wo.raw() & 0xFFF, 0b010);

        // Read-Write leaf with ECAP.SC=1 sets SNOOP bit 11.
        let rw_snp = IommuEntry::leaf_entry_with_snoop(p, true, true, true);
        assert!(rw_snp.is_present());
        assert!(rw_snp.is_readable());
        assert!(rw_snp.is_writable());
        assert!(rw_snp.is_snoop());
        assert_eq!(rw_snp.raw() & 0xFFF, 0x803);

        // Non-leaf directory entry has R|W (0b11), NO bit 2, NO SNOOP bit 11.
        let dir = IommuEntry::table_entry(p);
        assert!(dir.is_present());
        assert!(dir.is_readable());
        assert!(dir.is_writable());
        assert!(!dir.is_snoop());
        assert_eq!(dir.raw() & 0xFFF, 0b011);

        // Neither read nor write yields EMPTY (Not Present).
        assert_eq!(
            IommuEntry::leaf_entry_with_snoop(p, false, false, true),
            IommuEntry::EMPTY
        );
    }

    #[test]
    fn vtd_slpt_3level_and_4level_map_walk_unmap_and_bounds() {
        for levels in [SLPT_LEVELS_39BIT, SLPT_LEVELS_48BIT] {
            let mut alloc = HostSlptAlloc::new();
            let root = alloc.alloc_table().expect("root SLPT alloc");
            let mut flush_calls = 0usize;

            let rx_iova = IovaAddr::new(0x0001_0000_0000);
            let rx_phys = PhysAddr::new(0x0000_0200_0000);
            let tx_iova = IovaAddr::new(0x0001_0010_0000);
            let tx_phys = PhysAddr::new(0x0000_0210_0000);

            // SAFETY: host test tables allocated and owned by `alloc`.
            unsafe {
                iommu_map_levels_with(
                    root,
                    levels,
                    rx_iova,
                    rx_phys,
                    false,
                    true,
                    false,
                    &mut alloc,
                    host_phys_to_table,
                    |_, _| flush_calls += 1,
                )
                .expect("map RX write-only NetGrant page");

                iommu_map_levels_with(
                    root,
                    levels,
                    tx_iova,
                    tx_phys,
                    true,
                    false,
                    true,
                    &mut alloc,
                    host_phys_to_table,
                    |_, _| flush_calls += 1,
                )
                .expect("map TX read-only NetGrant page");

                assert!(flush_calls >= 2);
                assert_eq!(
                    iommu_walk_levels_with(root, levels, rx_iova, host_phys_to_table),
                    IommuWalkResult::Leaf {
                        phys: rx_phys,
                        read: false,
                        write: true,
                        snoop: false,
                        huge: false,
                    }
                );
                assert_eq!(
                    iommu_walk_levels_with(root, levels, tx_iova, host_phys_to_table),
                    IommuWalkResult::Leaf {
                        phys: tx_phys,
                        read: true,
                        write: false,
                        snoop: true,
                        huge: false,
                    }
                );

                // Kernel A base is NOT mapped in this SLPT.
                assert_eq!(
                    iommu_walk_levels_with(
                        root,
                        levels,
                        IovaAddr::new(0x0010_0000),
                        host_phys_to_table
                    ),
                    IommuWalkResult::NotMapped
                );

                // Unmap TX page -> immediately NotMapped; double unmap returns InvalidParams.
                iommu_unmap_levels_with(root, levels, tx_iova, host_phys_to_table, |_, _| {})
                    .expect("unmap TX page");
                assert_eq!(
                    iommu_walk_levels_with(root, levels, tx_iova, host_phys_to_table),
                    IommuWalkResult::NotMapped
                );
                assert_eq!(
                    iommu_unmap_levels_with(root, levels, tx_iova, host_phys_to_table, |_, _| {}),
                    Err(DmaError::InvalidParams)
                );

                // Out-of-bounds IOVA for 39-bit SLPT MUST fail.
                if levels == SLPT_LEVELS_39BIT {
                    assert_eq!(
                        iommu_map_levels_with(
                            root,
                            levels,
                            IovaAddr::new(1u64 << 39),
                            rx_phys,
                            true,
                            true,
                            false,
                            &mut alloc,
                            host_phys_to_table,
                            |_, _| {},
                        ),
                        Err(DmaError::InvalidParams)
                    );
                }

                let live_before_free = alloc.tables.len();
                iommu_free_tree_levels_with(root, levels - 1, &mut alloc, &host_phys_to_table);
                assert_eq!(alloc.tables.len(), 0, "all SLPT pages must be reclaimed");
                assert_eq!(alloc.freed, live_before_free);
            }
        }
    }
}

