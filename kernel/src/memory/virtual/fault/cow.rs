// kernel/src/memory/virtual/fault/cow.rs
//
// CoW fault handler — handles a write to a Copy-on-Write marked page.
// Layer 0 — no external dependencies except `spin`.

use super::handler::FaultAllocator;
use super::{FaultContext, FaultResult};
use crate::memory::core::{PageFlags, VirtAddr, PAGE_SIZE};
use crate::memory::cow::tracker::COW_TRACKER;
use crate::memory::virt::address_space::tlb::{shootdown_user, TlbFlushType};
use crate::memory::virt::page_table::PageTableEntry;
use crate::memory::virt::vma::VmaDescriptor;

/// The threads of the program that run elsewhere must see the new page too.
#[inline(always)]
unsafe fn flush_cow_tlb(page_addr: VirtAddr) {
    shootdown_user(crate::memory::virt::page_table::read_cr3(), TlbFlushType::Single(page_addr));
}

/// Handles a CoW fault (write to a read-only page with COW flag).
pub fn handle_cow_fault<A: FaultAllocator>(
    ctx: &FaultContext,
    vma: &VmaDescriptor,
    alloc: &A,
) -> FaultResult {
    let page_addr = VirtAddr::new(ctx.fault_addr.as_u64() & !(PAGE_SIZE as u64 - 1));

    let old_raw = alloc.read_pte_raw(page_addr);
    let old_entry = PageTableEntry::from_raw(old_raw);
    let old_frame = match old_entry.frame() {
        Some(frame) => frame,
        None => match alloc.translate(page_addr) {
            Some(phys) => crate::memory::core::Frame::containing(phys),
            None => {
                // Page not yet mapped + COW flag → demand paging first.
                return super::demand_paging::handle_demand_paging(ctx, vma, alloc);
            }
        },
    };

    let writable_flags = old_entry
        .to_page_flags()
        .clear(PageFlags::COW)
        .set(PageFlags::WRITABLE)
        .set(PageFlags::PRESENT);

    let tracked_ref_count = COW_TRACKER.tracked_ref_count(old_frame);
    let can_restore_in_place =
        tracked_ref_count.map_or(true, |rc| rc <= 1) || !old_entry.is_cow();

    if can_restore_in_place {
        let new_raw = PageTableEntry::from_page_flags(old_frame, writable_flags).raw();
        match alloc.compare_exchange_pte_raw(page_addr, old_raw, new_raw) {
            Ok(_) => {
                if tracked_ref_count.is_some() {
                    let _ = COW_TRACKER.dec(old_frame);
                }
                vma.record_cow_break();
                // SAFETY: canonical address.
                unsafe {
                    flush_cow_tlb(page_addr);
                }
                return FaultResult::Handled;
            }
            Err(actual_raw) => {
                let actual = PageTableEntry::from_raw(actual_raw);
                if actual.is_present() && !actual.is_cow() {
                    // Another CPU already restored write in place.
                    unsafe {
                        flush_cow_tlb(page_addr);
                    }
                    return FaultResult::Handled;
                }
            }
        }
    }

    // Page is still shared: copy to a new frame then publish
    // the PTE via CAS to serialize concurrent faults.
    let new_frame = match alloc.alloc_nonzeroed() {
        Ok(f) => f,
        Err(_) => {
            return FaultResult::Oom {
                addr: ctx.fault_addr,
            }
        }
    };

    // Copy data from old frame to new.
    // SAFETY: Both frames are mapped in the kernel physmap.
    unsafe {
        let src = (crate::memory::core::layout::PHYS_MAP_BASE.as_u64()
            + old_frame.start_address().as_u64()) as *const u8;
        let dst = (crate::memory::core::layout::PHYS_MAP_BASE.as_u64()
            + new_frame.start_address().as_u64()) as *mut u8;
        // SAFETY: src and dst are distinct physical frames, size PAGE_SIZE.
        core::ptr::copy_nonoverlapping(src, dst, PAGE_SIZE);
    }

    // Remap page with new flags (writable, clear COW).
    let new_raw = PageTableEntry::from_page_flags(new_frame, writable_flags).raw();
    match alloc.compare_exchange_pte_raw(page_addr, old_raw, new_raw) {
        Ok(_) => {
            let remaining = COW_TRACKER.dec(old_frame);
            if remaining == 0 {
                alloc.free_frame(old_frame);
            }
            vma.record_cow_break();
            // SAFETY: canonical address.
            unsafe {
                flush_cow_tlb(page_addr);
            }
            FaultResult::Handled
        }
        Err(actual_raw) => {
            alloc.free_frame(new_frame);
            let actual = PageTableEntry::from_raw(actual_raw);
            if actual.is_present() {
                // Another CPU probably won the race and already broke CoW.
                unsafe {
                    flush_cow_tlb(page_addr);
                }
                FaultResult::Handled
            } else {
                super::demand_paging::handle_demand_paging(ctx, vma, alloc)
            }
        }
    }
}
