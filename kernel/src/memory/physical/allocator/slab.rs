// kernel/src/memory/physical/allocator/slab.rs
//
// The size classes of the kernel heap, and the pages that SLUB (`slub.rs`) cuts into objects.
// Layer 0 — no external dependencies except `spin`.

use crate::memory::core::constants::{SLAB_MAX_OBJ_SIZE, SLAB_MIN_OBJ_SIZE};
use crate::memory::core::{AllocError, AllocFlags, Frame, PhysAddr};

// ─────────────────────────────────────────────────────────────────────────────
// SLAB SIZE CLASSES
// ─────────────────────────────────────────────────────────────────────────────

/// A class of objects of one size.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SizeClassInfo {
    pub size: usize,
    pub alignment: usize,
}

impl SizeClassInfo {
    pub const fn new(size: usize, alignment: usize) -> Self {
        SizeClassInfo { size, alignment }
    }
}

/// Standard size classes (8 B -> 2 KiB).
pub const SIZE_CLASSES: &[SizeClassInfo] = &[
    SizeClassInfo::new(8, 8),
    SizeClassInfo::new(16, 16),
    SizeClassInfo::new(32, 16),
    SizeClassInfo::new(64, 64),
    SizeClassInfo::new(128, 64),
    SizeClassInfo::new(256, 64),
    SizeClassInfo::new(512, 64),
    SizeClassInfo::new(1024, 64),
    SizeClassInfo::new(2048, 64),
];

pub const N_SIZE_CLASSES: usize = 9;

/// Returns size class index for `size` bytes,
/// or `None` if `size` exceeds 2 KiB.
#[inline]
pub const fn size_class_for(size: usize) -> Option<usize> {
    if size > SLAB_MAX_OBJ_SIZE {
        return None;
    }
    let size = if size < SLAB_MIN_OBJ_SIZE { SLAB_MIN_OBJ_SIZE } else { size };
    Some((size.next_power_of_two().trailing_zeros() - SLAB_MIN_OBJ_SIZE.trailing_zeros()) as usize)
}

const _: () = {
    let mut i = 0;
    while i < N_SIZE_CLASSES {
        assert!(SIZE_CLASSES[i].size == SLAB_MIN_OBJ_SIZE << i, "each size is twice the one before");
        i += 1;
    }
    assert!(SIZE_CLASSES.len() == N_SIZE_CLASSES && SIZE_CLASSES[N_SIZE_CLASSES - 1].size == SLAB_MAX_OBJ_SIZE);
};

/// Allocates a backing page for slab/slub.
///
/// Uses buddy as soon as it is ready to avoid double physical
/// allocations between vmalloc and slab/slub caches. Bootstrap bitmap
/// only serves as fallback prior to buddy initialization.
pub(crate) fn alloc_slab_backing_page() -> Result<PhysAddr, AllocError> {
    match crate::memory::physical::allocator::buddy::alloc_page(AllocFlags::NONE) {
        Ok(frame) => Ok(frame.start_address()),
        Err(AllocError::NotInitialized) => {
            let frame = crate::memory::physical::allocator::bitmap::BOOTSTRAP_BITMAP
                .alloc_frame(AllocFlags::NONE)?;
            Ok(frame.start_address())
        }
        Err(e) => Err(e),
    }
}

/// Gives back a page of [`alloc_slab_backing_page`], that nothing uses any more.
pub(crate) fn free_slab_backing_page(page: PhysAddr) -> Result<(), AllocError> {
    crate::memory::physical::allocator::buddy::free_page(Frame::from_phys_addr(page))
}
