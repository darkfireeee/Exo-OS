//! # memory/physical/allocator/buddy/mod.rs — Main Buddy physical allocator O(log n)
//!
//! Classical implementation of buddy system with per-order free-lists.
//! Layer 0 — no external dependencies.
//!
//! Principle:
//!   RAM is divided into blocks of size 2^order × PAGE_SIZE.
//!   Each order has a doubly-linked free-list.
//!   Allocation : traverse orders bottom-up to first available block,
//!                then split higher-order blocks.
//!   Free       : locate buddy and perform recursive coalescing.
//!
//! Invariants:
//!   - An order-k block has an address aligned to 2^k pages.
//!   - The buddy of block with address P is P ⊕ (1 << k).
//!   - Never any external fragmentation beyond 1 block of each order.

pub mod node;
mod pages;
pub mod zone;

pub use pages::{alloc_page, alloc_pages, free_page, free_pages};
pub use zone::{BuddyZone};

use core::sync::atomic::{AtomicBool, Ordering};
use crate::memory::core::{AllocError, AllocFlags, Frame, PhysAddr, ZoneType, PAGE_SIZE};

// ─────────────────────────────────────────────────────────────────────────────
// GLOBAL BUDDY ALLOCATOR — covers all zones
// ─────────────────────────────────────────────────────────────────────────────

/// Global buddy allocator covering all zones and NUMA nodes.
///
/// Allocation routing according to flags:
///   - AllocFlags::DMA    → BuddyZone DMA
///   - AllocFlags::DMA32  → BuddyZone DMA32
///   - Default           → BuddyZone Normal
pub struct GlobalBuddyAllocator {
    // One zone per ZoneType.
    zones: [BuddyZone; 4], // DMA, DMA32, Normal, Movable
    initialized: AtomicBool,
}

// SAFETY: GlobalBuddyAllocator is thread-safe via its internal spinlocks.
unsafe impl Sync for GlobalBuddyAllocator {}
unsafe impl Send for GlobalBuddyAllocator {}

impl Default for GlobalBuddyAllocator {
    fn default() -> Self {
        Self::new()
    }
}

impl GlobalBuddyAllocator {
    /// Where each zone keeps its start and its end.
    pub fn places_of_zones(&self) -> [*const [u64; 2]; 4] {
        const _: () = assert!(core::mem::offset_of!(BuddyZone, phys_start) == 0 && core::mem::offset_of!(BuddyZone, phys_end) == 8);
        self.zones.each_ref().map(|zone| core::ptr::from_ref(zone).cast())
    }

    pub const fn new() -> Self {
        GlobalBuddyAllocator {
            zones: [const { BuddyZone::new_uninit() }; 4],
            initialized: AtomicBool::new(false),
        }
    }

    /// Allocates `2^order` contiguous pages, in the best zone that has some (see [`zones_for`]).
    #[inline]
    pub fn alloc_pages(&self, order: usize, flags: AllocFlags) -> Result<Frame, AllocError> {
        if !self.initialized.load(Ordering::Acquire) {
            return Err(AllocError::NotInitialized);
        }
        // `NotInitialized` would send the kernel back to the allocator of the boot, whose pages now belong to
        // others: a small machine has no zone above 4 GiB, and that is not what it says.
        let mut refusal = AllocError::OutOfMemory;
        for &zone in zones_for(flags) {
            match self.zones[zone].alloc_pages(order, flags) {
                Err(AllocError::NotInitialized | AllocError::OutOfMemory) => {}
                Err(other) => refusal = other,
                given => return given,
            }
        }
        Err(refusal)
    }

    /// Frees a block of `2^order` pages.
    #[inline]
    pub fn free_pages(&self, frame: Frame, order: usize) -> Result<(), AllocError> {
        let phys = frame.start_address();
        // Determine enclosing zone
        for zone in &self.zones {
            if zone.is_initialized() && zone.phys_start <= phys && phys < zone.phys_end {
                return zone.free_pages(frame, order);
            }
        }
        Err(AllocError::ZoneUnavailable)
    }

    /// True for a page of the zone that serves the ordinary requests first. The low memory of a machine that has more
    /// stays available for the devices.
    fn is_ordinary(&self, frame: Frame) -> bool {
        let zone = zones_for(AllocFlags::NONE).iter().map(|&zone| &self.zones[zone]).find(|zone| zone.is_initialized());
        zone.is_some_and(|zone| (zone.phys_start..zone.phys_end).contains(&frame.start_address()))
    }

    /// Returns total number of free frames across all zones.
    pub fn total_free_frames(&self) -> usize {
        self.zones
            .iter()
            .filter(|z| z.is_initialized())
            .map(|z| z.free_frames())
            .sum()
        }

    /// Pages that the boot has given to the zones, whether they are free or not. Holes do not count.
    pub fn total_frames(&self) -> usize {
        self.zones
            .iter()
            .filter(|z| z.is_initialized())
            .map(|z| z.total_frames_count())
            .sum()
    }

    /// A page that the boot does not give, but that will be given back.
    pub fn is_only_kept(&self, frame: Frame) {
        let phys = frame.start_address();
        if let Some(zone) = self.zones.iter().find(|zone| zone.is_initialized() && (zone.phys_start..zone.phys_end).contains(&phys)) {
            zone.one_more_frame();
        }
    }

    /// Marks allocator as initialized.
    pub fn mark_initialized(&self) {
        self.initialized.store(true, Ordering::Release);
    }

    /// Initializes an allocator zone (called at boot, single-CPU).
    ///
    /// # Safety
    /// - Must be called EXACTLY ONCE per zone, before SMP.
    /// - `bitmap_buf` must be valid for `bitmap_words` × 8 bytes.
    pub unsafe fn init_zone(
        &self,
        zone_type: ZoneType,
        phys_start: PhysAddr,
        phys_end: PhysAddr,
        bitmap_buf: *mut u64,
        bitmap_words: usize,
    ) {
        let idx = (zone_type.index()).min(3);
        self.zones[idx].init(
            zone_type,
            phys_start,
            phys_end,
            bitmap_buf,
            bitmap_words,
        );
    }

    /// Adds a free frame range to initialized zones covering this range.
    ///
    /// # Safety
    /// - Concerned zones must be initialized.
    /// - Range must not contain active kernel memory.
    pub unsafe fn add_free_zone_region(&self, start: PhysAddr, end: PhysAddr) {
        for zone in &self.zones {
            if !zone.is_initialized() {
                continue;
            }
            let zs = zone.phys_start.as_u64();
            let ze = zone.phys_end.as_u64();
            let rs = start.as_u64();
            let re = end.as_u64();
            if rs >= ze || re <= zs {
                continue;
            } // no overlap
            let cs = rs.max(zs);
            let ce = re.min(ze);
            if cs >= ce {
                continue;
            }
            let first_pfn = ((cs - zs) / PAGE_SIZE as u64) as usize;
            let last_pfn = ((ce - zs) / PAGE_SIZE as u64) as usize;
            zone.add_free_range(first_pfn, last_pfn);
        }
    }
}

/// Zones that can serve a request, the best one first.
///
/// A device that only knows 32 bits of address gets nothing above 4 GiB, even when nothing is left below: it
/// would write somewhere else. The others start with the high memory, and keep the low one for the devices.
fn zones_for(flags: AllocFlags) -> &'static [usize] {
    const ISA: usize = 0;
    const BELOW_4_GIB: usize = 1;
    const ABOVE: usize = 2;
    const MOVABLE: usize = 3;
    match flags.required_zone() {
        ZoneType::Dma => &[ISA],
        ZoneType::Dma32 => &[BELOW_4_GIB, ISA],
        ZoneType::Movable => &[MOVABLE, ABOVE, BELOW_4_GIB],
        _ => &[ABOVE, BELOW_4_GIB],
    }
}

/// Global buddy allocator.
pub static BUDDY: GlobalBuddyAllocator = GlobalBuddyAllocator::new();

#[cfg(test)]
#[path = "tests.rs"]
mod tests;
