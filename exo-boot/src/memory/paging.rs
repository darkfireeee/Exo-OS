//! paging.rs — Bootloader initial page tables setup.
//!
//! RULE ARCH-01 (DOC1):
//!   "The bootloader establishes an initial mapping:
//!    - Identity: 0–4 GiB (for the bootloader itself and MMIO)
//!    - Higher-half: FFFF_FFFF_8000_0000 → 0 (for the kernel — PML4 index 511)"
//!
//! SYNCHRONIZATION: KERNEL_HIGHER_HALF_BASE = 0xFFFF_FFFF_8000_0000 (PML4[511]).
//!   Aligned with kernel/src/arch/x86_64/mod.rs::KERNEL_BASE.
//!
//! This module manages:
//!   1. Temporary UEFI page tables (before ExitBootServices)
//!   2. Final page tables for kernel handoff
//!
//! Architecture: PML4 → PDPT → PD → PT (4-level x86_64)
//! Page size: 4 KiB standard (PT entries) or 2 MiB large pages (PD entries)
//!
//! Tables are allocated in contiguous physical memory (UEFI AllocatePages
//! or, in BIOS mode, in the space reserved by stage2.asm at 0x70000).
//!
//! CONTRACT with handoff.rs: `PageTablesSetup.pml4_phys` is loaded into CR3
//! right before jumping to the kernel.

use super::{PAGE_SIZE, HUGE_PAGE_SIZE, KERNEL_HIGHER_HALF_BASE};

// ─── Page Table Constants ────────────────────────────────────────────────────

/// Number of entries in a page table (all levels).
pub const ENTRIES_PER_TABLE: usize = 512;

/// Size in bytes of a page table.
pub const TABLE_SIZE: usize = ENTRIES_PER_TABLE * 8; // 4096 bytes = PAGE_SIZE

/// Page entry flags (low bits of the 64-bit entry).
pub mod flags {
    /// Bit 0: Present — valid entry.
    pub const PRESENT:     u64 = 1 << 0;
    /// Bit 1: Read/Write — write allowed.
    pub const WRITABLE:    u64 = 1 << 1;
    /// Bit 2: User/Supervisor — accessible in user mode (ring 3).
    pub const USER:        u64 = 1 << 2;
    /// Bit 3: Write-Through — no write-back cache.
    pub const WRITE_THRU:  u64 = 1 << 3;
    /// Bit 4: Cache Disable — no caching.
    pub const NO_CACHE:    u64 = 1 << 4;
    /// Bit 5: Accessed — set by CPU on access.
    pub const ACCESSED:    u64 = 1 << 5;
    /// Bit 6: Dirty — set by CPU on write (PT only).
    pub const DIRTY:       u64 = 1 << 6;
    /// Bit 7 (PD/PDPT): Page Size — large page (2 MiB or 1 GiB).
    pub const HUGE:        u64 = 1 << 7;
    /// Bit 8: Global — not invalidated by TLB flush (PGE must be enabled).
    pub const GLOBAL:      u64 = 1 << 8;
    /// Bit 63: Execute Disable (NX) — requires EFER.NXE = 1.
    pub const NO_EXECUTE:  u64 = 1 << 63;

    /// Standard Read/Write/Present entry.
    pub const RW_PRESENT:  u64 = PRESENT | WRITABLE;
    /// Large 2 MiB Read/Write/Present page.
    pub const HUGE_RW:     u64 = PRESENT | WRITABLE | HUGE;
}

// ─── Page Table Abstraction ───────────────────────────────────────────────────

/// Mutable reference to a page table in physical memory.
/// Guarantees page-size aligned access.
pub struct PageTable {
    /// Pointer to the table (identity-mapped physical address).
    ptr: *mut [u64; ENTRIES_PER_TABLE],
}

impl PageTable {
    /// SAFETY: `phys_addr` must point to 4096 bytes allocated and aligned to PAGE_SIZE.
    unsafe fn from_phys(phys_addr: u64) -> Self {
        debug_assert!(phys_addr % PAGE_SIZE as u64 == 0,
            "Table de pages non alignée : {:#x}", phys_addr);
        Self { ptr: phys_addr as *mut [u64; ENTRIES_PER_TABLE] }
    }

    /// Reads the entry at index `idx`.
    fn read(&self, idx: usize) -> u64 {
        debug_assert!(idx < ENTRIES_PER_TABLE);
        // SAFETY: valid pointer and bounded index.
        unsafe { core::ptr::read_volatile(&(*self.ptr)[idx]) }
    }

    /// Writes the entry at index `idx`.
    fn write(&mut self, idx: usize, val: u64) {
        debug_assert!(idx < ENTRIES_PER_TABLE);
        // SAFETY: valid pointer and bounded index.
        unsafe { core::ptr::write_volatile(&mut (*self.ptr)[idx], val) }
    }

    /// Zeroes the entire table.
    #[allow(dead_code)]
    fn zero(&mut self) {
        // SAFETY: valid pointer, known size.
        unsafe { core::ptr::write_bytes(self.ptr as *mut u8, 0, TABLE_SIZE) }
    }

    /// Physical address of the table.
    #[allow(dead_code)]
    #[inline]
    fn phys_addr(&self) -> u64 { self.ptr as u64 }
}

// ─── Table Allocator ──────────────────────────────────────────────────────────

/// Simple allocator for page tables.
/// Uses a pre-allocated page pool.
struct TableAllocator {
    pool_base: u64,
    pool_size: usize,
    next_page: u64,
}

impl TableAllocator {
    fn new(pool_base: u64, pool_size: usize) -> Self {
        debug_assert!(pool_base % PAGE_SIZE as u64 == 0);
        debug_assert!(pool_size % PAGE_SIZE == 0);
        Self { pool_base, pool_size, next_page: pool_base }
    }

    fn allocate_table(&mut self) -> Result<u64, PageTablesError> {
        let used = (self.next_page - self.pool_base) as usize;
        if used + PAGE_SIZE > self.pool_size {
            return Err(PageTablesError::PoolExhausted {
                used_pages: used / PAGE_SIZE,
                total_pages: self.pool_size / PAGE_SIZE,
            });
        }
        let addr = self.next_page;
        // Zero-fill the freshly allocated table
        unsafe { core::ptr::write_bytes(addr as *mut u8, 0, PAGE_SIZE) };
        self.next_page += PAGE_SIZE as u64;
        Ok(addr)
    }
}

// ─── PageTablesSetup Structure ────────────────────────────────────────────────

/// Result of building the page tables.
///
/// Passed to `handoff_to_kernel()` via `BootInfo` / registers.
#[derive(Debug, Clone, Copy)]
pub struct PageTablesSetup {
    /// Physical address of the PML4 — to be loaded into CR3.
    pub pml4_phys:       u64,
    /// Physical address of the table pool (for BootInfo — reclaimable after init).
    pub pool_phys:       u64,
    /// Pool size in bytes.
    pub pool_size:       usize,
}

// ─── UEFI Construction ────────────────────────────────────────────────────────

/// Number of pages for the page table pool (UEFI).
/// 32 tables × 4096 bytes = 128 KiB, enough for 4 GiB identity + higher-half.
const UEFI_PAGE_TABLE_POOL_PAGES: usize = 32;

/// Builds the final page tables for handoff (UEFI path).
///
/// Mapping:
///   - Identity [0, 4 GiB]   → 2 MiB large pages (512 entries in 4 PDPT entries)
///   - Higher-half [FFFF_FFFF_8000_0000, +4 GiB] → same physical mapping (PML4[511])
///
/// RULES:
///   - BOOT-06: This function must be called AFTER ExitBootServices
///     (it allocates from the memory map, not via BootServices).
///   - ARCH-01: Identity mapping 0–4 GiB + higher-half required.
///
/// `pool_phys`: physical address of the 128 KiB pool pre-allocated by caller.
pub fn setup_kernel_page_tables(pool_phys: u64) -> Result<PageTablesSetup, PageTablesError> {
    let pool_size = UEFI_PAGE_TABLE_POOL_PAGES * PAGE_SIZE;
    let mut alloc = TableAllocator::new(pool_phys, pool_size);

    // ── PML4 ──────────────────────────────────────────────────────────────
    let pml4_phys = alloc.allocate_table()?;
    let mut pml4 = unsafe { PageTable::from_phys(pml4_phys) };

    // ── Identity PDPT (PML4 entry index 0: addresses 0–512 GiB) ──────────
    let pdpt_identity_phys = alloc.allocate_table()?;
    let mut pdpt_identity = unsafe { PageTable::from_phys(pdpt_identity_phys) };

    // Map 4 PDPT entries each with a PD of 512 × 2 MiB large pages = 4 × 1 GiB = 4 GiB
    for i in 0..4usize {
        let pd_phys = alloc.allocate_table()?;
        let mut pd  = unsafe { PageTable::from_phys(pd_phys) };

        let base_2mib = (i as u64) * 512 * HUGE_PAGE_SIZE as u64;
        for j in 0..ENTRIES_PER_TABLE {
            let phys = base_2mib + (j as u64) * HUGE_PAGE_SIZE as u64;
            pd.write(j, phys | flags::HUGE_RW | flags::GLOBAL);
        }

        pdpt_identity.write(i, pd_phys | flags::RW_PRESENT);
    }

    pml4.write(0, pdpt_identity_phys | flags::RW_PRESENT);

    // ── Higher-half PDPT (PML4 entry index 511: FFFF_FFFF_8000_0000) ─────
    // PML4 index for KERNEL_HIGHER_HALF_BASE = bits 47:39 = 511
    const HIGHER_HALF_PML4_IDX: usize = ((KERNEL_HIGHER_HALF_BASE >> 39) & 0x1FF) as usize;
    let pdpt_higher_phys = alloc.allocate_table()?;
    let mut pdpt_higher  = unsafe { PageTable::from_phys(pdpt_higher_phys) };

    // Reuse the same PDs as identity (same physical mapping)
    for i in 0..4usize {
        // Read the identity PDPT entry to retrieve the PD address
        let pd_entry = pdpt_identity.read(i);
        pdpt_higher.write(i, pd_entry); // Same PD, same flags
    }

    // HIGHER_HALF_PML4_IDX = 511 (computed from 0xFFFF_FFFF_8000_0000)
    // NOTE: No self-map here — the kernel sets up its own page tables
    //       after memory init (crate::memory::virt::address_space::KERNEL_AS).
    pml4.write(HIGHER_HALF_PML4_IDX, pdpt_higher_phys | flags::RW_PRESENT);

    Ok(PageTablesSetup {
        pml4_phys,
        pool_phys,
        pool_size,
    })
}

/// Allocates the page table pool via UEFI AllocatePages.
///
/// RULE BOOT-06: Must be called BEFORE ExitBootServices.
/// The pool will then be used by `setup_kernel_page_tables()`.
#[cfg(feature = "uefi-boot")]
pub fn allocate_page_table_pool(
    bt: &uefi::table::boot::BootServices,
) -> Result<u64, PageTablesError> {
    use uefi::table::boot::{AllocateType, MemoryType};

    let pages = UEFI_PAGE_TABLE_POOL_PAGES;
    let addr  = bt
        .allocate_pages(AllocateType::AnyPages, MemoryType::LOADER_DATA, pages)
        .map_err(|_| PageTablesError::AllocationFailed)?;

    // Zero-fill for safety
    unsafe { core::ptr::write_bytes(addr as *mut u8, 0, pages * PAGE_SIZE) };

    Ok(addr)
}

// ─── BIOS Construction ────────────────────────────────────────────────────────

/// Fixed BIOS pool address (stage2.asm reserves 0x70000–0x78000 = 32 KiB).
pub const BIOS_PAGE_TABLE_POOL: u64   = 0x0007_0000;
/// BIOS pool size.
pub const BIOS_PAGE_TABLE_POOL_SIZE: usize = 8 * PAGE_SIZE; // 32 KiB

/// Builds the page tables in the BIOS pool reserved by stage2.asm.
///
/// RULE: Called from exoboot_main_bios() before handoff.
/// Note: stage2.asm already initialized its own temporary identity tables
/// (at 0x70000) to enter long mode. This function REPLACES them with the
/// final kernel tables including the higher-half mapping.
pub fn setup_kernel_page_tables_bios() -> Result<PageTablesSetup, PageTablesError> {
    // Zero-fill the BIOS pool before use
    unsafe {
        core::ptr::write_bytes(
            BIOS_PAGE_TABLE_POOL as *mut u8,
            0,
            BIOS_PAGE_TABLE_POOL_SIZE,
        )
    };
    setup_kernel_page_tables(BIOS_PAGE_TABLE_POOL)
}

// ─── TLB Invalidation ─────────────────────────────────────────────────────────

/// Invalidates the entire TLB via CR3 reload.
/// Called after modifying page tables.
#[inline]
pub fn flush_tlb_full(new_cr3: u64) {
    // SAFETY: Write to CR3 — invalidates all TLB entries.
    unsafe {
        core::arch::asm!(
            "mov cr3, {0}",
            in(reg) new_cr3,
            options(nostack, preserves_flags),
        );
    }
}

/// Enables NX paging (NXE) in EFER.
/// Must be done before loading tables with the NX bit.
#[inline]
pub fn enable_nxe() {
    const IA32_EFER: u32 = 0xC000_0080;
    const EFER_NXE:  u64 = 1 << 11;

    // SAFETY: MSR access in ring 0 mode (bootloader).
    unsafe {
        let lo: u32;
        let hi: u32;
        core::arch::asm!(
            "rdmsr",
            in("ecx") IA32_EFER,
            out("eax") lo,
            out("edx") hi,
            options(nostack),
        );
        let mut efer: u64 = ((hi as u64) << 32) | (lo as u64);
        efer |= EFER_NXE;
        let lo = efer as u32;
        let hi = (efer >> 32) as u32;
        core::arch::asm!(
            "wrmsr",
            in("ecx") IA32_EFER,
            in("eax") lo,
            in("edx") hi,
            options(nostack),
        );
    }
}

// ─── Errors ───────────────────────────────────────────────────────────────────

#[derive(Debug)]
pub enum PageTablesError {
    /// Page table pool exhausted.
    PoolExhausted { used_pages: usize, total_pages: usize },
    /// UEFI allocation failed.
    AllocationFailed,
    /// Unaligned address provided.
    Misaligned { addr: u64, alignment: usize },
}

impl core::fmt::Display for PageTablesError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::PoolExhausted { used_pages, total_pages } =>
                write!(f, "Pool tables de pages épuisé : {}/{} pages", used_pages, total_pages),
            Self::AllocationFailed =>
                write!(f, "Allocation UEFI échouée pour tables de pages"),
            Self::Misaligned { addr, alignment } =>
                write!(f, "Adresse {:#x} non alignée sur {} bytes", addr, alignment),
        }
    }
}
