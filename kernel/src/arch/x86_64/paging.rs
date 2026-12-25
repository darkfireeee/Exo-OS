//! # arch/x86_64/paging.rs — TLB flush and page fault counters
//!
//! The page tables themselves are in `memory/virtual/page_table/`, and the first ones in `boot/high_half.rs`.

use core::sync::atomic::{AtomicUsize, Ordering};

/// Full TLB flush (all non-global entries)
#[inline(always)]
pub fn flush_tlb() {
    let cr3 = super::read_cr3();
    // SAFETY: rewriting the same value = standard TLB flush
    unsafe {
        super::write_cr3(cr3);
    }
}

static PAGE_FAULT_COUNT: AtomicUsize = AtomicUsize::new(0);
static TLB_SHOOTDOWN_COUNT: AtomicUsize = AtomicUsize::new(0);

pub fn page_fault_count() -> usize {
    PAGE_FAULT_COUNT.load(Ordering::Relaxed)
}
pub fn inc_page_fault() {
    PAGE_FAULT_COUNT.fetch_add(1, Ordering::Relaxed);
}
pub fn inc_tlb_shootdown() {
    TLB_SHOOTDOWN_COUNT.fetch_add(1, Ordering::Relaxed);
}
pub fn tlb_shootdown_count() -> usize {
    TLB_SHOOTDOWN_COUNT.load(Ordering::Relaxed)
}
