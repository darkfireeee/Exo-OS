// kernel/src/memory/heap/large/page.rs
//
// Allocations of exactly one physical page, without header nor registry entry.

use core::ptr::NonNull;
use core::sync::atomic::Ordering;

use super::vmalloc::VMALLOC_STATS;
use crate::memory::core::address::{phys_to_virt, virt_to_phys_physmap};
use crate::memory::core::constants::PAGE_SIZE;
use crate::memory::core::types::{AllocError, AllocFlags, Frame, VirtAddr};
use crate::memory::physical::allocator::buddy::{alloc_pages, free_pages};
use crate::memory::physical::frame::descriptor::{FrameFlags, FRAME_DESCRIPTORS};

/// Allocates one page, aligned on `PAGE_SIZE`.
pub(crate) fn alloc_page(flags: AllocFlags) -> Result<NonNull<u8>, AllocError> {
    let frame = alloc_pages(0, flags)?;
    let page = phys_to_virt(frame.phys_addr()).as_u64() as *mut u8;
    if flags.contains(AllocFlags::ZEROED) {
        // SAFETY: the physmap covers all the RAM, and this frame now belongs to the caller.
        unsafe { core::ptr::write_bytes(page, 0, PAGE_SIZE) };
    }
    NonNull::new(page).ok_or(AllocError::OutOfMemory)
}

/// Frees a page of `alloc_page`.
///
/// # Safety
/// `ptr` comes from `alloc_page`, and nothing uses that page any more.
pub(crate) unsafe fn free_page(ptr: NonNull<u8>) {
    let frame = Frame::from_phys_addr(virt_to_phys_physmap(VirtAddr::new(ptr.as_ptr() as u64)));
    // Already free: the buddy allocator owns its content.
    if FRAME_DESCRIPTORS.get(frame).flags().contains(FrameFlags::FREE) {
        VMALLOC_STATS.double_free.fetch_add(1, Ordering::Relaxed);
        return;
    }
    // Poison the page (helps detect UAF).
    // SAFETY: a whole page of the physmap, that the caller no longer uses.
    unsafe { core::ptr::write_bytes(ptr.as_ptr(), 0xAB, PAGE_SIZE) };
    if free_pages(frame, 0).is_err() {
        VMALLOC_STATS.corruption.fetch_add(1, Ordering::Relaxed);
    }
}
