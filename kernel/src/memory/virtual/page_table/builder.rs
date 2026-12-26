// kernel/src/memory/virtual/page_table/builder.rs
//
// Page table builder — incremental construction of a PML4.
// Fluent interface for kernel and user mappings at boot.
// Layer 0 — no external dependency except `spin`.

use crate::memory::core::{
    AllocError, AllocFlags, Frame, PageFlags, PhysAddr, VirtAddr,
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

    /// Returns the physical address of the constructed PML4.
    pub fn pml4_phys(&self) -> PhysAddr {
        self.pml4_phys
    }
}
