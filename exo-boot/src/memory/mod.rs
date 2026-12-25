//! memory/ — Bootloader memory management (before kernel/memory/).
//!
//! This module manages memory DURING boot, before the kernel
//! initializes its own allocator (kernel/src/memory/).
//!
//! IMPORTANT DISTINCTION:
//!   memory/ (this module) = BOOTLOADER only
//!   kernel/src/memory/  = Kernel memory management in Ring 0
//!   These two modules are INDEPENDENT (DOC10/BOOT-01).
//!
//! Responsibilities:
//!   1. `map.rs`     : Collect memory map (UEFI + E820) → unified BootInfo format
//!   2. `paging.rs`  : Initial page tables setup (identity + higher-half).
//!      The kernel will take over with its own page tables.
//!   3. `regions.rs` : Reserved regions (ACPI RSDP, MMIO, firmware)
//!
//! RULE BOOT-04: Each memory region must have an EXACT type in BootInfo.
//! RULE BOOT-03: BootInfo = formal contract — no uninitialized field.

pub mod map;
pub mod paging;
pub mod regions;

// ─── Re-exports ────────────────────────────────────────────────────────────────
pub use map::{MemoryMap, MemoryRegion, MemoryKind};
pub use paging::PageTablesSetup;

// ─── Global Constants ─────────────────────────────────────────────────────────

/// Page size (4 KB).
pub const PAGE_SIZE: usize = 4096;

/// Huge page size (2 MB).
pub const HUGE_PAGE_SIZE: usize = 2 * 1024 * 1024;

/// Start address of the kernel higher-half (Exo-OS convention).
/// The kernel is linked for this virtual address (PML4 index 511).
/// Synchronized with kernel/src/arch/x86_64/mod.rs::KERNEL_BASE.
pub const KERNEL_HIGHER_HALF_BASE: u64 = 0xFFFF_FFFF_8000_0000;

/// End of the memory that the kernel can read when it starts. All that is left for it (its file, BootInfo, page
/// tables, root volume) must be below. The loader itself can be anywhere: see `paging::mapped_end`.
pub const IDENTITY_MAP_END: u64 = 4 * 1024 * 1024 * 1024;

/// Maximum supported physical address (512 GB — practical x86_64 48-bit limit).
pub const MAX_PHYS_ADDR: u64 = 512 * 1024 * 1024 * 1024;

/// Maximum number of regions in the bootloader MemoryMap.
/// Large enough to handle complex NUMA/MMIO configurations.
pub const MAX_MEMORY_REGIONS: usize = 256;
