// kernel/src/memory/physical/allocator/mod.rs
//
// Allocator module — aggregates all physical page allocators.
// Layer 0 — no external dependencies except `spin`.

pub mod bitmap;
pub mod buddy;
pub mod numa_aware;
pub mod numa_hints;
pub mod slab;
pub mod slub;

// ─────────────────────────────────────────────────────────────────────────────
// MAIN RE-EXPORTS
// ─────────────────────────────────────────────────────────────────────────────

pub use numa_hints::{cpu_numa_node, numa_distance, set_numa_topology, NumaNode, SizeClass};

pub use bitmap::{BitmapAllocator, BOOTSTRAP_BITMAP};

pub use buddy::{alloc_page, alloc_pages, free_page, free_pages, GlobalBuddyAllocator, BUDDY};

pub use numa_aware::{
    get_current_policy, set_current_policy, NumaAllocContext, NumaAllocator, NumaPolicy,
    PageAllocator, NUMA_ALLOCATOR, NUMA_STATS,
};

pub use slab::{
    alloc as slab_alloc, free as slab_free, init_all as slab_init_all, register_slab_page_provider,
    size_class_for, SizeClassInfo, SlabCache, SlabCacheStats, SlabPageProvider, N_SIZE_CLASSES,
    SIZE_CLASSES, SLAB_CACHES,
};

pub use slub::{
    alloc as slub_alloc, free as slub_free, init_all as slub_init_all, SlubCache, SlubCacheStats,
    SLUB_CACHES,
};

// ─────────────────────────────────────────────────────────────────────────────
// GLOBAL ALLOCATOR INIT
// ─────────────────────────────────────────────────────────────────────────────

use crate::memory::core::{Frame, PhysAddr, PAGE_SIZE};

/// Initialization order of allocators (called from memory::init()).
///
/// 1. EmergencyPool (already initialized before anything else — EMERGENCY-01 RULE)
/// 2. BitmapAllocator (early boot)
/// 3. BuddyAllocator  (after physmap init)
/// 4. SlabAllocator   (after buddy)
/// 5. SlubAllocator   (optional, replaces slab in production)
/// 6. NumaAllocator   (after ACPI topology)
pub fn init_phase1_bitmap(phys_start: PhysAddr, phys_end: PhysAddr) {
    // SAFETY: Single-CPU, before SMP init, called only once.
    unsafe {
        BOOTSTRAP_BITMAP.init(phys_start, phys_end);
    }
}

pub fn init_phase2_free_region(start: PhysAddr, end: PhysAddr) {
    // SAFETY: Single-CPU, called from E820/UEFI map parser.
    unsafe {
        BOOTSTRAP_BITMAP.add_free_region(start, end);
    }
}

/// Gives a range of free memory to the zones, without the pages that the boot has already used.
///
/// # Safety
/// - Buddy zones initialized, physmap operational, single-CPU.
/// - Nobody uses this memory.
pub unsafe fn init_phase2b_buddy_free_region(start: PhysAddr, end: PhysAddr) {
    let (mut run, end) = (start.as_u64(), end.as_u64());
    let give = |from: u64, to: u64| {
        if from < to {
            // SAFETY: contract of this function.
            unsafe { BUDDY.add_free_zone_region(PhysAddr::new(from), PhysAddr::new(to)) };
        }
    };
    // The boot only takes pages in the window of its bitmap: beyond, everything is free.
    for page in (run..end.min(BOOTSTRAP_BITMAP.window_end())).step_by(PAGE_SIZE) {
        if BOOTSTRAP_BITMAP.tracked_is_free(Frame::containing(PhysAddr::new(page))) == Some(false) {
            give(run, page);
            run = page + PAGE_SIZE as u64;
        }
    }
    give(run, end);
}

/// Initializes SLUB/Slab after buddy is operational.
pub fn init_phase3_slab_slub() {
    slab_init_all();
    slub_init_all();
}

pub fn init_phase4_numa(active_nodes_mask: u8) {
    NUMA_ALLOCATOR.init(active_nodes_mask);
}
