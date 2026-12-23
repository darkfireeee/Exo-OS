// kernel/src/memory/heap/allocator/hybrid.rs
//
// Hybrid heap allocator — dispatch between SLUB (<= 2 KiB), one physical page
// (<= 4 KiB) and large (> 4 KiB).
// Single interface for the kernel heap.
// Layer 0 — no external dependencies except `spin`.

use core::ptr::NonNull;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use super::size_classes::{heap_size_class_for, HEAP_LARGE_THRESHOLD, HEAP_SIZE_CLASSES};
use crate::memory::core::constants::PAGE_SIZE;
use crate::memory::core::{AllocError, AllocFlags};
use crate::memory::physical::allocator::slub::SLUB_CACHES;

// ─────────────────────────────────────────────────────────────────────────────
// STATISTICS
// ─────────────────────────────────────────────────────────────────────────────

pub struct HybridAllocStats {
    pub small_allocs: AtomicU64,
    pub small_frees: AtomicU64,
    pub large_allocs: AtomicU64,
    pub large_frees: AtomicU64,
    pub oom_count: AtomicU64,
    pub current_inuse: AtomicU64,
}

impl Default for HybridAllocStats {
    fn default() -> Self {
        Self::new()
    }
}

impl HybridAllocStats {
    pub const fn new() -> Self {
        HybridAllocStats {
            small_allocs: AtomicU64::new(0),
            small_frees: AtomicU64::new(0),
            large_allocs: AtomicU64::new(0),
            large_frees: AtomicU64::new(0),
            oom_count: AtomicU64::new(0),
            current_inuse: AtomicU64::new(0),
        }
    }
}

pub static HEAP_STATS: HybridAllocStats = HybridAllocStats::new();

// ─────────────────────────────────────────────────────────────────────────────
// HYBRID ALLOCATOR
// ─────────────────────────────────────────────────────────────────────────────

/// Allocator backend used (SLUB or Large).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AllocBackend {
    Slub,
    Page,
    Large,
}

/// Backend for a request. `free` calls it again with the same layout, so nothing has to be
/// recorded about a page: the large allocator keeps a header and one of its few registry
/// entries for each block, and the pages of the file cache alone used them all up.
#[inline]
const fn backend_for(size: usize, align: usize) -> AllocBackend {
    if size <= HEAP_LARGE_THRESHOLD {
        // T5-001 FIX: SLUB only guarantees 64 bytes of alignment.
        if align <= 64 {
            AllocBackend::Slub
        } else {
            AllocBackend::Large
        }
    } else if size <= PAGE_SIZE && align <= PAGE_SIZE {
        AllocBackend::Page
    } else {
        AllocBackend::Large
    }
}

static HYBRID_ENABLED: AtomicBool = AtomicBool::new(false);

pub fn init() {
    HYBRID_ENABLED.store(true, Ordering::Release);
}

/// Returns true when the kernel heap allocator accepts allocations.
#[inline]
pub fn is_heap_ready() -> bool {
    HYBRID_ENABLED.load(Ordering::Acquire)
}

/// Allocates `size` bytes with minimum `align`.
///
/// - If size <= 2048: uses SLUB.
/// - If size <= 4096: uses one physical page.
/// - Otherwise: uses large allocator (vmalloc).
pub fn alloc(size: usize, align: usize, flags: AllocFlags) -> Result<NonNull<u8>, AllocError> {
    if !HYBRID_ENABLED.load(Ordering::Acquire) {
        return Err(AllocError::NotInitialized);
    }

    let user_size = if size == 0 { 8 } else { size };

    let backend = backend_for(user_size, align);
    if backend == AllocBackend::Slub {
        // Small allocation via SLUB
        let sc_entry = heap_size_class_for(user_size).ok_or(AllocError::InvalidParams)?;
        let slab_idx = HEAP_SIZE_CLASSES[sc_entry].slab_idx;
        match SLUB_CACHES[slab_idx].alloc(flags) {
            Ok(ptr) => {
                HEAP_STATS.small_allocs.fetch_add(1, Ordering::Relaxed);
                HEAP_STATS
                    .current_inuse
                    .fetch_add(user_size as u64, Ordering::Relaxed);
                Ok(ptr)
            }
            Err(_e) => {
                // Robustness fallback: if SLUB is not yet ready or fails
                // intermittently, attempt large allocator to avoid early panic
                // during boot.
                match crate::memory::heap::large::vmalloc::kalloc_aligned(
                    user_size, align, flags,
                ) {
                    Ok(ptr) => {
                        HEAP_STATS.large_allocs.fetch_add(1, Ordering::Relaxed);
                        HEAP_STATS
                            .current_inuse
                            .fetch_add(user_size as u64, Ordering::Relaxed);
                        Ok(ptr)
                    }
                    Err(e2) => {
                        HEAP_STATS.oom_count.fetch_add(1, Ordering::Relaxed);
                        Err(e2)
                    }
                }
            }
        }
    } else {
        let result = if backend == AllocBackend::Page {
            crate::memory::heap::large::page::alloc_page(flags)
        } else {
            // Large or high-alignment (> 64 B) allocation via vmalloc
            crate::memory::heap::large::vmalloc::kalloc_aligned(user_size, align, flags)
        };
        match result {
            Ok(ptr) => {
                HEAP_STATS.large_allocs.fetch_add(1, Ordering::Relaxed);
                HEAP_STATS
                    .current_inuse
                    .fetch_add(user_size as u64, Ordering::Relaxed);
                Ok(ptr)
            }
            Err(e) => {
                HEAP_STATS.oom_count.fetch_add(1, Ordering::Relaxed);
                Err(e)
            }
        }
    }
}

/// Frees a pointer allocated by `alloc`.
///
/// # Safety
/// `ptr` must have been allocated by `alloc()` with the same `size` and `align`.
/// Must not be used after this call.
pub unsafe fn free(ptr: NonNull<u8>, size: usize, align: usize) {
    let user_size = if size == 0 { 8 } else { size };

    if backend_for(user_size, align) == AllocBackend::Page {
        // SAFETY: same layout as in `alloc`, which returned a page of `alloc_page`.
        unsafe { crate::memory::heap::large::page::free_page(ptr) };
        HEAP_STATS.large_frees.fetch_add(1, Ordering::Relaxed);
        HEAP_STATS
            .current_inuse
            .fetch_sub(user_size as u64, Ordering::Relaxed);
        return;
    }

    // If the pointer corresponds to a vmalloc block (including small->large fallback),
    // it must be freed via kfree regardless of requested size.
    if let Some(usable) = crate::memory::heap::large::vmalloc::kalloc_usable_size(ptr) {
        crate::memory::heap::large::vmalloc::kfree(ptr, usable);
        HEAP_STATS.large_frees.fetch_add(1, Ordering::Relaxed);
        HEAP_STATS
            .current_inuse
            .fetch_sub(usable as u64, Ordering::Relaxed);
        return;
    }

    if user_size <= HEAP_LARGE_THRESHOLD {
        let sc_entry = match heap_size_class_for(user_size) {
            Some(i) => i,
            None => return,
        };
        let slab_idx = HEAP_SIZE_CLASSES[sc_entry].slab_idx;
        SLUB_CACHES[slab_idx].free(ptr);
        HEAP_STATS.small_frees.fetch_add(1, Ordering::Relaxed);
        // Decrement simply; stats may briefly underestimate under
        // contention but never cause incorrect behavior.
        HEAP_STATS
            .current_inuse
            .fetch_sub(user_size as u64, Ordering::Relaxed);
    } else {
        crate::memory::heap::large::vmalloc::kfree(ptr, user_size);
        HEAP_STATS.large_frees.fetch_add(1, Ordering::Relaxed);
        HEAP_STATS
            .current_inuse
            .fetch_sub(user_size as u64, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_backend_boundaries() {
        assert_eq!(backend_for(1, 1), AllocBackend::Slub);
        assert_eq!(backend_for(2048, 64), AllocBackend::Slub);
        assert_eq!(backend_for(2048, 128), AllocBackend::Large);
        assert_eq!(backend_for(2049, 1), AllocBackend::Page);
        assert_eq!(backend_for(4096, 4096), AllocBackend::Page);
        assert_eq!(backend_for(4096, 8192), AllocBackend::Large);
        assert_eq!(backend_for(4097, 8), AllocBackend::Large);
    }
}
