// kernel/src/memory/heap/large/vmalloc.rs
//
// Allocator for large kernel allocations (> 2048 bytes).
// Uses the space VMALLOC_BASE -> VMALLOC_BASE + VMALLOC_SIZE.
// Each allocation is preceded by a VmallocHeader (64 bytes, cacheline-aligned).
//
// LAYER 0 — no dependencies on scheduler/ipc/fs/process.
// Only internal dependency: physical::allocator::buddy, core::layout, core::types.

use core::ptr::NonNull;
use core::sync::atomic::{AtomicU64, Ordering};

use crate::memory::core::address::phys_to_virt;
use crate::memory::core::constants::PAGE_SIZE;
use crate::memory::core::layout::PHYS_MAP_BASE;
use crate::memory::core::types::{AllocError, AllocFlags, Frame, PhysAddr};
use crate::memory::core::BUDDY_MAX_ORDER;
use crate::memory::physical::allocator::buddy::{alloc_pages, free_pages};
use crate::memory::physical::frame::descriptor::{FrameFlags, FRAME_DESCRIPTORS, MAX_PHYS_FRAMES};

// ─────────────────────────────────────────────────────────────────────────────
// VMALLOC ALLOCATION HEADER
// ─────────────────────────────────────────────────────────────────────────────

/// Magic to detect corruption or double-free.
const VMALLOC_MAGIC: u64 = 0xDEAD_BEEF_CAFE_BABE;
/// Flag indicating header is valid (not freed).
const HEADER_ALIVE: u32 = 0xAB_CD_12_34;
/// Flag for a freed header.
const HEADER_FREED: u32 = 0xDE_AD_00_00;

/// Header preceding each vmalloc allocation.
/// Size: 64 bytes (one cache line), always aligned to 64.
#[repr(C, align(64))]
pub struct VmallocHeader {
    /// Anti-corruption magic.
    magic: u64,
    /// Requested size by caller (excluding header).
    user_size: usize,
    /// Actual number of allocated pages (includes header pages).
    page_count: usize,
    /// Requested alignment (power of 2).
    alignment: usize,
    /// State (HEADER_ALIVE / HEADER_FREED).
    state: u32,
    /// Buddy order of underlying physical allocation.
    buddy_order: u32,
    /// Physical address of first frame.
    phys_base: u64,
    /// Padding to reach exactly 64 bytes.
    _pad: [u8; 16],
}

const _: () = assert!(core::mem::size_of::<VmallocHeader>() == 64);
const _: () = assert!(core::mem::align_of::<VmallocHeader>() == 64);

/// Finds the header of an allocation, which is always just before the pointer given to the
/// caller. The page of the header is marked in `FRAME_DESCRIPTORS`: no other memory passes for
/// an allocation, whatever it contains, and a pointer is only good once.
fn header_of(user_addr: u64) -> Option<(NonNull<VmallocHeader>, Frame)> {
    let header_addr = user_addr.checked_sub(core::mem::size_of::<VmallocHeader>() as u64)?;
    let phys = header_addr.checked_sub(PHYS_MAP_BASE.as_u64())?;
    let frame = Frame::from_phys_addr(PhysAddr::new(phys));
    if user_addr % 64 != 0
        || frame.pfn() as usize >= MAX_PHYS_FRAMES
        || !FRAME_DESCRIPTORS.get(frame).flags().contains(FrameFlags::HEAP_HEADER)
    {
        return None;
    }
    let header = NonNull::new(header_addr as *mut VmallocHeader)?;
    // SAFETY: a page of a live allocation, aligned (checked above).
    header_metadata_valid(unsafe { header.as_ref() }, user_addr).then_some((header, frame))
}

// ─────────────────────────────────────────────────────────────────────────────
// INTERNAL VMALLOC ALLOCATOR
// ─────────────────────────────────────────────────────────────────────────────

/// Statistics for the vmalloc allocator.
pub struct VmallocStats {
    pub alloc_count: AtomicU64,
    pub free_count: AtomicU64,
    pub bytes_inuse: AtomicU64,
    pub pages_inuse: AtomicU64,
    pub oom_count: AtomicU64,
    pub double_free: AtomicU64,
    pub corruption: AtomicU64,
    pub large_allocs: AtomicU64, // size > 1 MiB
}

impl VmallocStats {
    const fn new() -> Self {
        VmallocStats {
            alloc_count: AtomicU64::new(0),
            free_count: AtomicU64::new(0),
            bytes_inuse: AtomicU64::new(0),
            pages_inuse: AtomicU64::new(0),
            oom_count: AtomicU64::new(0),
            double_free: AtomicU64::new(0),
            corruption: AtomicU64::new(0),
            large_allocs: AtomicU64::new(0),
        }
    }
}

pub static VMALLOC_STATS: VmallocStats = VmallocStats::new();

// ─────────────────────────────────────────────────────────────────────────────
// PUBLIC API
// ─────────────────────────────────────────────────────────────────────────────

/// Computes byte offset of user payload within the backing block so that
/// both the 64-byte [`VmallocHeader`] fits at offset 0 and the returned
/// pointer satisfies `align` (assumed to be a power of 2 >= 8).
#[inline]
fn user_offset_for(align: usize) -> usize {
    let header_sz = core::mem::size_of::<VmallocHeader>();
    let mask = align.saturating_sub(1);
    (header_sz + mask) & !mask
}

/// Calculates the number of pages required for `size` bytes + header.
#[inline]
fn pages_needed(size: usize, align: usize) -> usize {
    let total = size.saturating_add(user_offset_for(align));
    (total + PAGE_SIZE - 1) / PAGE_SIZE
}

/// Calculates the minimum buddy order to cover `pages` pages.
#[inline]
fn order_for_pages(pages: usize) -> u32 {
    let mut order = 0u32;
    let mut cap = 1usize;
    while cap < pages {
        cap <<= 1;
        order += 1;
    }
    order
}

#[inline]
fn header_metadata_valid(header: &VmallocHeader, user_addr: u64) -> bool {
    if header.magic != VMALLOC_MAGIC || header.state != HEADER_ALIVE {
        return false;
    }
    if header.user_size == 0
        || header.page_count == 0
        || header.alignment == 0
        || !header.alignment.is_power_of_two()
        || header.buddy_order as usize > BUDDY_MAX_ORDER
    {
        return false;
    }
    if header.phys_base & (PAGE_SIZE as u64 - 1) != 0 {
        return false;
    }
    let block = PHYS_MAP_BASE.as_u64().saturating_add(header.phys_base);
    if block.saturating_add(user_offset_for(header.alignment) as u64) != user_addr {
        return false;
    }
    let expected_pages = pages_needed(header.user_size, header.alignment);
    if expected_pages != header.page_count {
        return false;
    }
    let expected_order = order_for_pages(header.page_count);
    if expected_order != header.buddy_order {
        return false;
    }
    header.page_count <= (1usize << header.buddy_order)
}

/// Allocates `size` bytes with `alignment` (power of 2, minimum 8).
/// Allocation is bounded by full pages.
///
/// # Errors
/// - `AllocError::OutOfMemory` — no frames available.
/// - `AllocError::InvalidParams` — zero size or alignment not a power of 2.
pub fn kalloc(size: usize, flags: AllocFlags) -> Result<NonNull<u8>, AllocError> {
    kalloc_aligned(size, 8, flags)
}

/// Allocates `size` bytes honoring power-of-2 `align` (clamped at least to 8, or `PAGE_SIZE` for DMA).
pub fn kalloc_aligned(
    size: usize,
    align: usize,
    flags: AllocFlags,
) -> Result<NonNull<u8>, AllocError> {
    if size == 0 || align == 0 || !align.is_power_of_two() {
        return Err(AllocError::InvalidParams);
    }

    let eff_align = if flags.contains(AllocFlags::DMA) {
        align.max(PAGE_SIZE)
    } else {
        align.max(8)
    };
    let pages = pages_needed(size, eff_align);
    let order = order_for_pages(pages);
    if order as usize > BUDDY_MAX_ORDER {
        VMALLOC_STATS.oom_count.fetch_add(1, Ordering::Relaxed);
        return Err(AllocError::OutOfMemory);
    }

    // Allocate physical frames via buddy.
    let frame = alloc_pages(order as usize, flags)?;
    let phys_base = frame.phys_addr();

    // Obtain virtual address via physmap.
    let virt_base = phys_to_virt(phys_base);

    // The user object starts at the requested alignment, the header just before it.
    let user_ptr = virt_base.as_u64() + user_offset_for(eff_align) as u64;
    let header_ptr = (user_ptr - core::mem::size_of::<VmallocHeader>() as u64) as *mut VmallocHeader;

    // SAFETY: the physmap covers all the RAM, these frames belong to this call, and
    // `user_offset_for` leaves room for the header.
    unsafe {
        header_ptr.write(VmallocHeader {
            magic: VMALLOC_MAGIC,
            user_size: size,
            page_count: pages,
            alignment: eff_align,
            state: HEADER_ALIVE,
            buddy_order: order,
            phys_base: phys_base.as_u64(),
            _pad: [0u8; 16],
        });
    }

    let header_phys = header_ptr as u64 - PHYS_MAP_BASE.as_u64();
    FRAME_DESCRIPTORS
        .get(Frame::from_phys_addr(PhysAddr::new(header_phys)))
        .set_flag(FrameFlags::HEAP_HEADER);

    // Update statistics.
    VMALLOC_STATS.alloc_count.fetch_add(1, Ordering::Relaxed);
    VMALLOC_STATS
        .bytes_inuse
        .fetch_add(size as u64, Ordering::Relaxed);
    VMALLOC_STATS
        .pages_inuse
        .fetch_add(pages as u64, Ordering::Relaxed);
    if size > 1024 * 1024 {
        VMALLOC_STATS.large_allocs.fetch_add(1, Ordering::Relaxed);
    }

    // Zero-fill if requested.
    if flags.contains(AllocFlags::ZEROED) {
        // SAFETY: Entire allocated region is valid; user_ptr + size < end of region.
        unsafe {
            core::ptr::write_bytes(user_ptr as *mut u8, 0, size);
        }
    }

    // SAFETY: buddy returned a valid frame, user_ptr is non-null.
    Ok(unsafe { NonNull::new_unchecked(user_ptr as *mut u8) })
}

/// Frees an allocation created by `kalloc`.
///
/// # Safety
/// `ptr` must have been returned by `kalloc` and not already freed.
pub unsafe fn kfree(ptr: NonNull<u8>, _hint_size: usize) {
    // Find the header preceding the user area.
    let user_addr = ptr.as_ptr() as u64;
    let Some((mut header, header_frame)) = header_of(user_addr) else {
        // Not an allocation, or already freed: a leak is better than a corrupt heap.
        VMALLOC_STATS.corruption.fetch_add(1, Ordering::Relaxed);
        return;
    };
    // SAFETY: the header of a live allocation, which the caller gives back.
    let header = unsafe { header.as_mut() };

    let user_size = header.user_size;
    let page_count = header.page_count;
    let buddy_order = header.buddy_order;
    let phys_base = PhysAddr::new(header.phys_base);

    // Mark as freed before calling buddy (memory fence).
    header.state = HEADER_FREED;
    core::sync::atomic::fence(Ordering::Release);
    FRAME_DESCRIPTORS.get(header_frame).clear_flag(FrameFlags::HEAP_HEADER);

    // Poison user zone (helps detect UAF).
    core::ptr::write_bytes(user_addr as *mut u8, 0xAB, user_size);

    // Free physical frames via buddy.
    if free_pages(Frame::from_phys_addr(phys_base), buddy_order as usize).is_err() {
        VMALLOC_STATS.corruption.fetch_add(1, Ordering::Relaxed);
        return;
    }

    // Update statistics.
    VMALLOC_STATS.free_count.fetch_add(1, Ordering::Relaxed);
    VMALLOC_STATS
        .bytes_inuse
        .fetch_sub(user_size as u64, Ordering::Relaxed);
    VMALLOC_STATS
        .pages_inuse
        .fetch_sub(page_count as u64, Ordering::Relaxed);
}

/// Reallocates `ptr` with a new size.
///
/// # Safety
/// `ptr` must be valid (returned by `kalloc`).
pub unsafe fn krealloc(
    ptr: NonNull<u8>,
    _old_size: usize,
    new_size: usize,
    flags: AllocFlags,
) -> Result<NonNull<u8>, AllocError> {
    if new_size == 0 {
        kfree(ptr, _old_size);
        return Err(AllocError::InvalidParams);
    }

    let user_addr = ptr.as_ptr() as u64;
    let (mut header, _) = header_of(user_addr).ok_or(AllocError::InvalidParams)?;
    // SAFETY: the header of a live allocation, used by its owner.
    let header = unsafe { header.as_mut() };
    let old_user_size = header.user_size;
    let old_pages = header.page_count;
    let old_align = header.alignment;
    let new_pages = pages_needed(new_size, old_align);
    if old_pages == new_pages {
        // Update user_size in header.
        header.user_size = new_size;
        if new_size >= old_user_size {
            VMALLOC_STATS
                .bytes_inuse
                .fetch_add((new_size - old_user_size) as u64, Ordering::Relaxed);
        } else {
            VMALLOC_STATS
                .bytes_inuse
                .fetch_sub((old_user_size - new_size) as u64, Ordering::Relaxed);
        }
        return Ok(ptr);
    }

    // Allocate + copy + free, preserving original alignment.
    let new_ptr = kalloc_aligned(new_size, old_align, flags)?;
    let copy_len = old_user_size.min(new_size);
    core::ptr::copy_nonoverlapping(ptr.as_ptr(), new_ptr.as_ptr(), copy_len);
    kfree(ptr, old_user_size);
    Ok(new_ptr)
}

/// Returns user size of allocation pointed to by `ptr`,
/// or `None` if it was not made by `kalloc`.
///
/// # Safety
/// `ptr` must be an address returned by `kalloc`.
pub unsafe fn kalloc_usable_size(ptr: NonNull<u8>) -> Option<usize> {
    // SAFETY: the header of a live allocation.
    header_of(ptr.as_ptr() as u64).map(|(header, _)| unsafe { header.as_ref() }.user_size)
}
