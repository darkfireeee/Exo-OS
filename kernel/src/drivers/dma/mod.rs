//! # drivers/dma.rs
//!
//! DMA Manager GI-03
//! Responsible: DMA allocation, mappings, cleanup
//!
//! Specification GI-03 §5 — sys_dma_map. MANDATORY ORDER: COW BEFORE query_perms (FIX-68)
//! 0 TODO, 0 STUB.

mod map;
mod memory;
mod mmio;
mod pages;
mod records;
#[cfg(test)]
mod tests;

pub use map::{revoke_all_map_for_pid, sys_dma_map, sys_dma_sync_for_pid, sys_dma_unmap};
pub use memory::{revoke_all_alloc_for_pid, sys_dma_alloc_for_pid, sys_dma_free_for_pid};
pub use mmio::{revoke_all_mmio, sys_mmio_map_for_pid, sys_mmio_unmap_for_pid};
pub use records::{
    CowError, DMA_ALLOC_TABLE, DMA_MAP_TABLE, DmaAllocRecord, DmaAllocTable, DmaRecord,
    PageProtection, PinnedPage, dma_alloc_size_for_pid,
};

use core::sync::atomic::{AtomicU64, Ordering};

const PAGE_SIZE: usize = 4096;
const MAX_DMA_ALLOC_RECORDS: usize = 128;

pub static BOOT_TSC_KHZ: AtomicU64 = AtomicU64::new(0);

#[inline]
pub fn init_boot_tsc_khz() -> u64 {
    let khz = crate::arch::x86_64::cpu::tsc::tsc_khz();
    BOOT_TSC_KHZ.store(khz, Ordering::Release);
    khz
}

/// True if a device reaches memory of `pid`, or `pid` the registers of a device.
pub fn holds_memory(pid: u32) -> bool {
    records::DMA_MAP_TABLE.read().iter().any(|record| record.pid == pid) || records::holds_given_memory(pid)
}
