//! Root and context tables: what the unit reads for each device.

use core::sync::atomic::{compiler_fence, AtomicU64, Ordering};
use spin::Mutex;

use crate::memory::core::types::PhysAddr;
use super::vtd::INTEL_VTD;

// ─────────────────────────────────────────────────────────────────────────────
// ROOT TABLE & CONTEXT TABLE (Intel format)
// ─────────────────────────────────────────────────────────────────────────────

/// Root Table entry (256 entries, one per PCI bus).
/// Each entry points to a Context Table of 256 entries.
#[repr(C, align(16))]
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct RootEntry {
    pub lo: u64,
    pub hi: u64,
}

impl RootEntry {
    pub const EMPTY: Self = RootEntry { lo: 0, hi: 0 };
    pub const PRESENT: u64 = 1;

    #[cfg(test)]
    #[inline]
    pub const fn is_present(self) -> bool {
        self.lo & Self::PRESENT != 0
    }
    #[cfg(test)]
    #[inline]
    pub const fn context_table_phys(self) -> PhysAddr {
        PhysAddr::new(self.lo & 0xFFFF_FFFF_FFFF_F000)
    }
    #[inline]
    pub fn set_context_table(&mut self, phys: PhysAddr) {
        self.lo = (phys.as_u64() & 0xFFFF_FFFF_FFFF_F000) | Self::PRESENT;
        self.hi = 0;
    }
}

/// The Root Table = 4096 bytes = 256 × RootEntry.
#[repr(C, align(4096))]
pub struct RootTable {
    pub entries: [RootEntry; 256],
}

impl RootTable {
    pub const fn new_zeroed() -> Self {
        Self {
            entries: [RootEntry::EMPTY; 256],
        }
    }

    pub fn zero(&mut self) {
        // SAFETY: RootEntry is Copy and zero-initializable.
        unsafe {
            core::ptr::write_bytes(self.entries.as_mut_ptr(), 0, 256);
        }
        compiler_fence(Ordering::SeqCst);
    }
}

/// Context Table entry (one per device:function).
#[repr(C, align(16))]
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct ContextEntry {
    pub lo: u64,
    pub hi: u64,
}

impl ContextEntry {
    pub const EMPTY: Self = ContextEntry { lo: 0, hi: 0 };
    pub const PRESENT: u64 = 1;
    /// Translation type: 00 = untranslated (SLPT), 01 = translated (ATS), 10 = passthrough.
    pub const TT_MASK: u64 = 0b11 << 2;
    pub const TT_TRANSLATED: u64 = 0b00 << 2;
    #[cfg(test)]
    pub const TT_PASSTHROUGH: u64 = 0b10 << 2;

    #[inline]
    pub const fn is_present(self) -> bool {
        self.lo & Self::PRESENT != 0
    }

    #[inline]
    pub const fn translation_type(self) -> u64 {
        self.lo & Self::TT_MASK
    }

    #[inline]
    pub const fn is_translated(self) -> bool {
        self.is_present()
            && self.translation_type() == Self::TT_TRANSLATED
            && self.slpt_phys().as_u64() != 0
    }

    #[cfg(test)]
    #[inline]
    pub const fn is_passthrough(self) -> bool {
        self.is_present() && self.translation_type() == Self::TT_PASSTHROUGH
    }

    #[inline]
    pub const fn slpt_phys(self) -> PhysAddr {
        PhysAddr::new(self.lo & 0xFFFF_FFFF_FFFF_F000)
    }

    #[inline]
    pub const fn domain_id(self) -> u16 {
        ((self.hi >> 8) & 0xFFFF) as u16
    }

    #[cfg(test)]
    #[inline]
    pub const fn aw(self) -> u8 {
        (self.hi & 0x7) as u8
    }

    /// Configures for a translated second-level domain.
    pub fn set_translated(&mut self, sl_phys: PhysAddr, domain_id: u16, aw: u8) {
        // AW (Address Width): 1=39-bit (3-level), 2=48-bit (4-level), 3=57-bit (5-level).
        // lo[63:12] = SL root table ptr, lo[3:2] = TT (00b), lo[0] = P (1)
        self.lo = (sl_phys.as_u64() & 0xFFFF_FFFF_FFFF_F000) | Self::TT_TRANSLATED | Self::PRESENT;
        // hi[23:8] = Domain ID, hi[2:0] = AW
        self.hi = ((domain_id as u64) << 8) | (aw as u64 & 0x7);
    }
}

/// Context Table = 4096 bytes = 256 × ContextEntry.
#[repr(C, align(4096))]
pub struct ContextTable {
    pub entries: [ContextEntry; 256],
}

impl ContextTable {
    pub const fn new_zeroed() -> Self {
        Self {
            entries: [ContextEntry::EMPTY; 256],
        }
    }

    pub fn zero(&mut self) {
        // SAFETY: self.entries is a contiguous array of 256 ContextEntry; write_bytes cleanly overwrites it.
        unsafe {
            core::ptr::write_bytes(self.entries.as_mut_ptr(), 0, 256);
        }
        compiler_fence(Ordering::SeqCst);
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// STATIC HARDWARE TABLES (4 KiB-aligned in kernel BSS)
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(all(target_arch = "x86_64", target_os = "none"))]
pub(super) const STATIC_CONTEXT_BUSES: usize = 4;

#[cfg(all(target_arch = "x86_64", target_os = "none"))]
pub(super) static mut VTD_ROOT_TABLE: RootTable = RootTable::new_zeroed();

#[cfg(all(target_arch = "x86_64", target_os = "none"))]
pub(super) static mut VTD_CONTEXT_TABLES: [ContextTable; STATIC_CONTEXT_BUSES] = [
    ContextTable::new_zeroed(),
    ContextTable::new_zeroed(),
    ContextTable::new_zeroed(),
    ContextTable::new_zeroed(),
];

/// Physical addresses of dynamically buddy-allocated 4 KiB `ContextTable` pages for
/// PCI buses `>= STATIC_CONTEXT_BUSES` (covers full PCIe 256-bus topology `0..=255`).
#[cfg(all(target_arch = "x86_64", target_os = "none"))]
static VTD_DYNAMIC_CONTEXT_BUSES: [AtomicU64; 256] = [const { AtomicU64::new(0) }; 256];

#[cfg(all(target_arch = "x86_64", target_os = "none"))]
pub(super) static VTD_CONTEXT_LOCK: Mutex<()> = Mutex::new(());

/// Looks up the existing `ContextTable` pointer for PCI `bus` (`0..=255`) without allocating.
///
/// # Safety
/// Caller MUST hold `VTD_CONTEXT_LOCK`.
#[cfg(all(target_arch = "x86_64", target_os = "none"))]
pub(super) unsafe fn lookup_context_table_for_bus(bus: u8) -> Option<*mut ContextTable> {
    let idx = bus as usize;
    if idx < STATIC_CONTEXT_BUSES {
        let ctxs = &mut *core::ptr::addr_of_mut!(VTD_CONTEXT_TABLES);
        return Some(&mut ctxs[idx] as *mut ContextTable);
    }
    let pa = VTD_DYNAMIC_CONTEXT_BUSES[idx].load(Ordering::Acquire);
    if pa == 0 {
        return None;
    }
    let va = crate::memory::core::address::phys_to_virt(PhysAddr::new(pa));
    Some(va.as_u64() as *mut ContextTable)
}

/// Ensures PCI `bus` (`0..=255`) has a valid 4 KiB `ContextTable` linked into `VTD_ROOT_TABLE`,
/// allocating a zeroed frame via `BuddyIommuFrameAlloc` on demand for buses `>= 4`.
/// Returns `(table_ptr, newly_linked)`.
///
/// # Safety
/// Caller MUST hold `VTD_CONTEXT_LOCK` (or be in single-threaded Stage0 bootstrap).
#[cfg(all(target_arch = "x86_64", target_os = "none"))]
pub(super) unsafe fn ensure_context_table_for_bus(bus: u8) -> Option<(*mut ContextTable, bool)> {
    use crate::memory::dma::iommu::page_table::{BuddyIommuFrameAlloc, IommuFrameAlloc};

    if let Some(existing) = lookup_context_table_for_bus(bus) {
        return Some((existing, false));
    }

    let mut alloc = BuddyIommuFrameAlloc;
    let ctx_pa = alloc.alloc_table()?;
    let ctx_va = crate::memory::core::address::phys_to_virt(ctx_pa);
    let ctx_ptr = ctx_va.as_u64() as *mut ContextTable;

    // Flush the freshly zeroed 4 KiB ContextTable before publishing its RootEntry.
    vtd_clflush_if_incoherent(ctx_ptr as *const u8, core::mem::size_of::<ContextTable>());
    VTD_DYNAMIC_CONTEXT_BUSES[bus as usize].store(ctx_pa.as_u64(), Ordering::Release);

    let rt = &mut *core::ptr::addr_of_mut!(VTD_ROOT_TABLE);
    let root_entry = &mut rt.entries[bus as usize];
    root_entry.set_context_table(ctx_pa);
    compiler_fence(Ordering::SeqCst);
    vtd_clflush_if_incoherent(
        root_entry as *const RootEntry as *const u8,
        core::mem::size_of::<RootEntry>(),
    );
    Some((ctx_ptr, true))
}

// ─────────────────────────────────────────────────────────────────────────────
// CACHE COHERENCY HELPER (`ECAP.C == 0`, Intel VT-d Spec §10.4.3)
// ─────────────────────────────────────────────────────────────────────────────

/// Flushes CPU cache lines covering `[ptr, ptr + len)` whenever any active DRHD
/// reports non-coherent page walks (`ECAP.C == 0`).
pub fn vtd_clflush_if_incoherent(ptr: *const u8, len: usize) {
    #[cfg(all(target_arch = "x86_64", target_os = "none"))]
    {
        if ptr.is_null() || len == 0 || INTEL_VTD.all_units_coherent() {
            return;
        }
        const CACHE_LINE_SIZE: usize = 64;
        let start = (ptr as usize) & !(CACHE_LINE_SIZE - 1);
        let end = (ptr as usize).saturating_add(len);
        let mut addr = start;
        while addr < end {
            // SAFETY: caller passes a valid mapped kernel VA (Root/Context/SLPT table);
            // `clflush` serializes the modified entry out to main memory for non-coherent VT-d walks.
            unsafe {
                crate::arch::x86_64::cpu::fpu::clflush(addr as *const u8);
            }
            addr = addr.saturating_add(CACHE_LINE_SIZE);
        }
        crate::arch::x86_64::memory_barrier();
    }
    #[cfg(not(all(target_arch = "x86_64", target_os = "none")))]
    {
        let _ = (ptr, len);
    }
}
