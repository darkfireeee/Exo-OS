// kernel/src/memory/virtual/fault/demand_paging.rs
//
// Demand paging — allocates and maps a page on first access.
//   - Anonymous: guaranteed zero-fill (fresh frame from buddy + ZEROED flag)
//   - File:      what the file has there (`FilePages`)
//   - Shared:    the page that all those who share the area have
//   - Device, Direct: already mapped, should never reach here
//
// Layer 0 — no scheduler/process/ipc/fs dependencies.


use super::handler::FaultAllocator;
use super::{FaultContext, FaultResult};
use crate::memory::core::{phys_to_virt, PageFlags, VirtAddr, PAGE_SIZE};
use crate::memory::virt::vma::{FilePage, VmaBacking, VmaDescriptor};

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
            return FaultResult::Oom { addr: page_addr };
        }
    };
    match alloc.map_page(page_addr, frame, flags) {
        Ok(_) => FaultResult::Handled,
        Err(_) => {
            alloc.free_frame(frame);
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
            alloc_zero_map(page_addr, vma.page_flags, alloc)
        }

        // ── FILE-BACKED: what the file has there ─────────────────────────────
        VmaBacking::File => {
            let Some(file) = &vma.file else {
                return FaultResult::Segfault { addr: ctx.fault_addr };
            };
            let Ok(frame) = alloc.alloc_nonzeroed() else {
                return FaultResult::Oom { addr: ctx.fault_addr };
            };
            // SAFETY: a new page, that nobody else has, and that is written whole.
            let page = unsafe { &mut *(phys_to_virt(frame.start_address()).as_u64() as *mut [u8; PAGE_SIZE]) };
            file.fill(vma.offset_of(page_addr), page);
            if alloc.map_page(page_addr, frame, vma.page_flags).is_err() {
                alloc.free_frame(frame);
                return FaultResult::Oom { addr: ctx.fault_addr };
            }
            FaultResult::Handled
        }

        // ── SHARED: the page that all those who share the area have ──────────
        VmaBacking::Shared => {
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
                FaultResult::Handled
            } else {
                FaultResult::Oom { addr: ctx.fault_addr }
            }
        }

        // ── DEVICE, DIRECT: all their pages are there from the start ─────────
        VmaBacking::Device | VmaBacking::Direct => FaultResult::Segfault { addr: ctx.fault_addr },
    }
}
