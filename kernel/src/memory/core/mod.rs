// kernel/src/memory/core/mod.rs
//
// Core module — fundamental types and constants for memory management.
// Layer 0 — no external kernel dependencies.

pub mod address;
pub mod constants;
pub mod layout;
pub mod types;

// ─── Public re-exports ────────────────────────────────────────────────────────

pub use constants::{
    BUDDY_MAX_ORDER, BUDDY_ORDER_COUNT,
    HUGE_PAGE_SIZE, MAX_CPUS, PAGE_SIZE,
    PER_CPU_POOL_BATCH, PER_CPU_POOL_BATCH_ORDER, PER_CPU_POOL_SIZE,
    ZONE_DMA32_END,
};

pub use types::{
    AllocError, AllocFlags, Frame, PageFlags, PhysAddr, VirtAddr,
    ZoneType};

pub use address::{
    align_up, is_aligned,
    kernel_virt_to_phys, phys_to_virt};

pub use layout::{
    fixmap_slot_addr,
    FIXMAP_BASE, FIXMAP_EDU_MMIO, FIXMAP_END, FIXMAP_HPET, FIXMAP_IOAPIC_BASE, FIXMAP_IOAPIC_COUNT, FIXMAP_LAPIC,
    FIXMAP_NIC_MMIO, FIXMAP_NIC_MMIO_AUX, FIXMAP_VTD_BASE, PHYS_MAP_BASE};
