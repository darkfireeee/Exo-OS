// kernel/src/memory/virtual/page_table/builder.rs
//
// Page table builder — incremental construction of a PML4.
// Fluent interface for kernel and user mappings at boot.
// Layer 0 — no external dependency except `spin`.

use crate::memory::core::{
    AllocError, AllocFlags, Frame, PageFlags, PhysAddr, VirtAddr, HUGE_PAGE_SIZE, PAGE_SIZE,
};
use crate::memory::virt::page_table::walker::{FrameAllocatorForWalk, PageTableWalker};
use crate::memory::virt::page_table::x86_64::{phys_to_table_mut, read_cr3};

// ─────────────────────────────────────────────────────────────────────────────
// PAGE TABLE BUILDER
// ─────────────────────────────────────────────────────────────────────────────

/// Builder allowing the construction of a complete page table.
pub struct PageTableBuilder<'a, A: FrameAllocatorForWalk> {
    pml4_phys: PhysAddr,
    alloc: &'a A,
    walker: PageTableWalker,
}

impl<'a, A: FrameAllocatorForWalk> PageTableBuilder<'a, A> {
    /// Creates a builder with a freshly allocated PML4.
    pub fn new(alloc: &'a A) -> Result<Self, AllocError> {
        let pml4_frame = alloc.alloc_frame(AllocFlags::ZEROED)?;
        let pml4_phys = pml4_frame.start_address();
        Ok(PageTableBuilder {
            pml4_phys,
            alloc,
            walker: PageTableWalker::new(pml4_phys),
        })
    }

    /// Creates a builder on an existing PML4.
    pub fn from_existing(pml4_phys: PhysAddr, alloc: &'a A) -> Self {
        PageTableBuilder {
            pml4_phys,
            alloc,
            walker: PageTableWalker::new(pml4_phys),
        }
    }

    /// Maps a single page.
    pub fn map_page(
        &mut self,
        virt: VirtAddr,
        frame: Frame,
        flags: PageFlags,
    ) -> Result<&mut Self, AllocError> {
        self.walker.map(virt, frame, flags, self.alloc)?;
        Ok(self)
    }

    /// Maps a contiguous physical range to a contiguous virtual range.
    pub fn map_range(
        &mut self,
        virt_start: VirtAddr,
        phys_start: PhysAddr,
        size_bytes: usize,
        flags: PageFlags,
    ) -> Result<&mut Self, AllocError> {
        let n_pages = (size_bytes + PAGE_SIZE - 1) / PAGE_SIZE;
        for i in 0..n_pages {
            let v = VirtAddr::new(virt_start.as_u64() + (i * PAGE_SIZE) as u64);
            let p = PhysAddr::new(phys_start.as_u64() + (i * PAGE_SIZE) as u64);
            self.walker
                .map(v, Frame::containing(p), flags, self.alloc)?;
        }
        Ok(self)
    }

    /// Maps the entire kernel physmap (PHYS_MAP_BASE → physical 0).
    /// `phys_size` is the total detected RAM size.
    pub fn map_physmap(&mut self, phys_size: u64) -> Result<&mut Self, AllocError> {
        let phys_map_base = crate::memory::core::layout::PHYS_MAP_BASE;
        let flags = PageFlags::KERNEL_DATA;

        let page_size = PAGE_SIZE as u64;
        let huge_size = HUGE_PAGE_SIZE as u64;
        let mut offset = 0u64;
        while offset < phys_size {
            let remaining = phys_size - offset;
            let virt = VirtAddr::new(phys_map_base.as_u64() + offset);
            let phys = PhysAddr::new(offset);
            if remaining >= huge_size
                && (virt.as_u64() & (huge_size - 1)) == 0
                && phys.is_aligned(huge_size)
            {
                self.walker.map_huge_2m(virt, phys, flags, self.alloc)?;
                offset = offset.saturating_add(huge_size);
            } else {
                self.walker
                    .map(virt, Frame::containing(phys), flags, self.alloc)?;
                offset = offset.saturating_add(page_size);
            }
        }
        Ok(self)
    }

    /// Shares the kernel half (PML4[256..512]) of the active table: the same kernel everywhere.
    ///
    /// # Safety
    /// Must be called when the active PML4 is complete and valid.
    pub unsafe fn copy_kernel_entries(&mut self) -> &mut Self {
        let current_pml4 = phys_to_table_mut(read_cr3());
        let new_pml4 = phys_to_table_mut(self.pml4_phys);
        for i in 256..512 {
            new_pml4[i] = current_pml4[i];
        }
        self
    }

    /// Clears the user half of the PML4 (indices 0..256).
    ///
    /// # Safety
    /// `pml4_phys` points to a valid PML4.
    pub unsafe fn clear_user_entries(&mut self) -> &mut Self {
        let pml4 = phys_to_table_mut(self.pml4_phys);
        for i in 0..256 {
            pml4[i].clear();
        }
        self
    }

    /// Returns the physical address of the constructed PML4.
    pub fn pml4_phys(&self) -> PhysAddr {
        self.pml4_phys
    }

    /// Consumes the builder and returns the PML4.
    pub fn build(self) -> PhysAddr {
        self.pml4_phys
    }
}
