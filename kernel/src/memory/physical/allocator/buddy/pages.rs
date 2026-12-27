//! What the rest of the kernel asks for: pages, first from the hands of the CPU that asks.

use super::{node, BUDDY};
use crate::memory::core::{AllocError, AllocFlags, Frame, ZoneType, PER_CPU_POOL_BATCH_ORDER};
use crate::memory::physical::frame::descriptor::FRAME_DESCRIPTORS;
use crate::memory::physical::frame::pool;

/// Allocates `2^order` contiguous physical pages.
pub fn alloc_pages(order: usize, flags: AllocFlags) -> Result<Frame, AllocError> {
    if order == 0 && flags.required_zone() == ZoneType::Normal {
        let more = || BUDDY.alloc_pages(PER_CPU_POOL_BATCH_ORDER, AllocFlags::NONE).ok();
        if let Some(frame) = pool::take(more) {
            if flags.contains(AllocFlags::ZEROED) {
                // SAFETY: a page that nobody else has.
                unsafe { node::zero_pages(frame.start_address(), 0) };
            }
            return Ok(frame);
        }
    }
    match BUDDY.alloc_pages(order, flags) {
        // The last pages may be in the hands of the CPUs, and their neighbours cannot be joined meanwhile.
        Err(AllocError::OutOfMemory) if pool::empty_all(give_back) => BUDDY.alloc_pages(order, flags),
        answer => answer,
    }
}

/// Frees a block of `2^order` pages.
pub fn free_pages(frame: Frame, order: usize) -> Result<(), AllocError> {
    // A device may still write there: see `drivers/dma/records.rs`.
    if order == 0 && FRAME_DESCRIPTORS.get(frame).keep_if_pinned() {
        return Ok(());
    }
    if order == 0 && BUDDY.is_ordinary(frame) && pool::keep(frame, give_back) {
        return Ok(());
    }
    BUDDY.free_pages(frame, order)
}

fn give_back(frame: Frame) {
    let answer = BUDDY.free_pages(frame, 0);
    debug_assert!(answer.is_ok(), "a page of a pool is refused");
}

/// Allocates exactly 1 physical page (order 0).
#[inline(always)]
pub fn alloc_page(flags: AllocFlags) -> Result<Frame, AllocError> {
    alloc_pages(0, flags)
}

/// Frees exactly 1 physical page.
#[inline(always)]
pub fn free_page(frame: Frame) -> Result<(), AllocError> {
    free_pages(frame, 0)
}
