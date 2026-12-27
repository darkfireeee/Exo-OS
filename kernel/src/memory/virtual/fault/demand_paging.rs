// kernel/src/memory/virtual/fault/demand_paging.rs
//
// Demand paging — allocates and maps a page on first access.
//   - Anonymous: guaranteed zero-fill (fresh frame from buddy + ZEROED flag)
//   - File:      what the file has there (`FilePages`)
//   - Shared:    the page that all those who share the area have
//   - Device, Direct: already mapped, should never reach here
//
// Layer 0 — no scheduler/process/ipc/fs dependencies.

use core::sync::atomic::{AtomicU64, Ordering};

use super::handler::FaultAllocator;
use super::{FaultContext, FaultResult};
use crate::memory::core::{phys_to_virt, PageFlags, VirtAddr, PAGE_SIZE};
use crate::memory::virt::vma::{FilePage, VmaBacking, VmaDescriptor};

// ─────────────────────────────────────────────────────────────────────────────
// DEMAND PAGING STATISTICS
// ─────────────────────────────────────────────────────────────────────────────

pub struct DemandPagingStats {
    pub anon_faults: AtomicU64,
    pub file_faults: AtomicU64,
    pub shared_faults: AtomicU64,
    pub oom_count: AtomicU64,
    pub map_errors: AtomicU64,
    /// Total pages allocated as zero-fill.
    pub zero_fill_pages: AtomicU64,
    /// Pages filled from a file.
    pub file_filled_pages: AtomicU64,
}

impl Default for DemandPagingStats {
    fn default() -> Self {
        Self::new()
    }
}

impl DemandPagingStats {
    pub const fn new() -> Self {
        DemandPagingStats {
            anon_faults: AtomicU64::new(0),
            file_faults: AtomicU64::new(0),
            shared_faults: AtomicU64::new(0),
            oom_count: AtomicU64::new(0),
            map_errors: AtomicU64::new(0),
            zero_fill_pages: AtomicU64::new(0),
            file_filled_pages: AtomicU64::new(0),
        }
    }
}

pub static DEMAND_PAGING_STATS: DemandPagingStats = DemandPagingStats::new();

// ─────────────────────────────────────────────────────────────────────────────
// INTERNAL HELPER: allocate + map zero page
// ─────────────────────────────────────────────────────────────────────────────

#[inline(always)]
fn alloc_zero_map<A: FaultAllocator>(
    page_addr: VirtAddr,
    flags: PageFlags,
    alloc: &A,
) -> FaultResult {
    let frame = match alloc.alloc_zeroed() {
        Ok(f) => f,
        Err(_) => {
            DEMAND_PAGING_STATS
                .oom_count
                .fetch_add(1, Ordering::Relaxed);
            return FaultResult::Oom { addr: page_addr };
        }
    };
    DEMAND_PAGING_STATS
        .zero_fill_pages
        .fetch_add(1, Ordering::Relaxed);
    match alloc.map_page(page_addr, frame, flags) {
        Ok(_) => FaultResult::Handled,
        Err(_) => {
            alloc.free_frame(frame);
            DEMAND_PAGING_STATS
                .map_errors
                .fetch_add(1, Ordering::Relaxed);
            FaultResult::Oom { addr: page_addr }
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// MAIN HANDLER
// ─────────────────────────────────────────────────────────────────────────────

/// Handles a demand paging fault (page not present, legitimate access on valid VMA).
///
/// See the top of this file.
pub fn handle_demand_paging<A: FaultAllocator>(
    ctx: &FaultContext,
    vma: &VmaDescriptor,
    alloc: &A,
) -> FaultResult {
    let page_addr = VirtAddr::new(ctx.fault_addr.as_u64() & !(PAGE_SIZE as u64 - 1));

    match vma.backing {
        // ── ANONYMOUS: zero-fill ─────────────────────────────────────────────
        VmaBacking::Anonymous => {
            DEMAND_PAGING_STATS
                .anon_faults
                .fetch_add(1, Ordering::Relaxed);
            let result = alloc_zero_map(page_addr, vma.page_flags, alloc);
            if result.is_handled() {
                vma.record_fault();
            }
            result
        }

        // ── FILE-BACKED: what the file has there ─────────────────────────────
        VmaBacking::File => {
            DEMAND_PAGING_STATS
                .file_faults
                .fetch_add(1, Ordering::Relaxed);
            let Some(file) = &vma.file else {
                return FaultResult::Segfault { addr: ctx.fault_addr };
            };
            let Ok(frame) = alloc.alloc_nonzeroed() else {
                DEMAND_PAGING_STATS.oom_count.fetch_add(1, Ordering::Relaxed);
                return FaultResult::Oom { addr: ctx.fault_addr };
            };
            // SAFETY: a new page, that nobody else has, and that is written whole.
            let page = unsafe { &mut *(phys_to_virt(frame.start_address()).as_u64() as *mut [u8; PAGE_SIZE]) };
            file.fill(vma.offset_of(page_addr), page);
            if alloc.map_page(page_addr, frame, vma.page_flags).is_err() {
                alloc.free_frame(frame);
                DEMAND_PAGING_STATS.map_errors.fetch_add(1, Ordering::Relaxed);
                return FaultResult::Oom { addr: ctx.fault_addr };
            }
            DEMAND_PAGING_STATS.file_filled_pages.fetch_add(1, Ordering::Relaxed);
            vma.record_fault();
            FaultResult::Handled
        }

        // ── SHARED: the page that all those who share the area have ──────────
        VmaBacking::Shared => {
            DEMAND_PAGING_STATS
                .shared_faults
                .fetch_add(1, Ordering::Relaxed);
            let offset = vma.offset_of(page_addr);
            let give = || alloc.alloc_zeroed().ok();
            let frame = match (&vma.pages, &vma.file) {
                (Some(pages), _) => pages.page(offset / PAGE_SIZE as u64, give),
                (None, Some(file)) => match file.shared_page(offset, &give) {
                    FilePage::Here(frame) => Some(frame),
                    FilePage::PastTheEnd => return FaultResult::Segfault { addr: ctx.fault_addr },
                    FilePage::NoMemory => None,
                },
                (None, None) => return FaultResult::Segfault { addr: ctx.fault_addr },
            };
            if frame.is_some_and(|frame| alloc.map_page(page_addr, frame, vma.page_flags).is_ok()) {
                vma.record_fault();
                FaultResult::Handled
            } else {
                DEMAND_PAGING_STATS.oom_count.fetch_add(1, Ordering::Relaxed);
                FaultResult::Oom { addr: ctx.fault_addr }
            }
        }

        // ── DEVICE, DIRECT: all their pages are there from the start ─────────
        VmaBacking::Device | VmaBacking::Direct => FaultResult::Segfault { addr: ctx.fault_addr },
    }
}
