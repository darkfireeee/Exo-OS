//! The pages of a driver: made present, writable by it alone, and mapped.

use crate::memory::virt::page_table::{FrameAllocatorForWalk, PageTableWalker, WalkResult};
use crate::memory::virt::{
    handle_page_fault, FaultAllocator, FaultCause, FaultContext, FaultResult, UserAddressSpace,
    VmaFlags,
};
use crate::memory::{alloc_page, free_page, AllocFlags, Frame, PageFlags, PhysAddr, VirtAddr};

use super::records::{CowError, PageProtection, PinnedPage, align_down, pin_frame, user_as_for_pid};

pub(super) struct UserFaultAllocator<'a> {
    pub(super) user_as: &'a UserAddressSpace,
}

impl FrameAllocatorForWalk for UserFaultAllocator<'_> {
    fn alloc_frame(&self, flags: AllocFlags) -> Result<Frame, crate::memory::AllocError> {
        alloc_page(flags)
    }
}

impl FaultAllocator for UserFaultAllocator<'_> {
    fn alloc_zeroed(&self) -> Result<Frame, crate::memory::AllocError> {
        alloc_page(AllocFlags::ZEROED)
    }

    fn alloc_nonzeroed(&self) -> Result<Frame, crate::memory::AllocError> {
        alloc_page(AllocFlags::NONE)
    }

    fn free_frame(&self, frame: Frame) {
        let _ = free_page(frame);
    }

    fn map_page(
        &self,
        virt: VirtAddr,
        frame: Frame,
        flags: PageFlags,
    ) -> Result<(), crate::memory::AllocError> {
        // SAFETY: self.user_as is a valid UserAddressSpace (borrowed for the
        // lifetime of the allocator); map_page inserts a 4 KiB PTE for `frame`
        // into its tables, using `self` as the page table allocator.
        unsafe { self.user_as.map_page(virt, frame, flags, self) }
    }

    fn remap_flags(
        &self,
        virt: VirtAddr,
        flags: PageFlags,
    ) -> Result<(), crate::memory::AllocError> {
        let mut walker = PageTableWalker::new(self.user_as.pml4_phys());
        walker.remap_flags(virt, flags)
    }

    fn translate(&self, virt: VirtAddr) -> Option<PhysAddr> {
        self.user_as.translate(virt)
    }

    fn read_pte_raw(&self, virt: VirtAddr) -> u64 {
        let walker = PageTableWalker::new(self.user_as.pml4_phys());
        walker.read_pte_raw(virt)
    }

    fn compare_exchange_pte_raw(&self, virt: VirtAddr, current: u64, new: u64) -> Result<(), u64> {
        let walker = PageTableWalker::new(self.user_as.pml4_phys());
        // SAFETY: `virt` designates a 4 KiB PTE belonging to this user address space.
        unsafe { walker.compare_exchange_leaf_raw(virt, current, new) }
    }
}

pub(super) mod page_tables {
    use super::*;

    pub fn resolve_cow_or_fault(
        pid: u32,
        vaddr: usize,
        prot: PageProtection,
    ) -> Result<(), CowError> {
        let user_as = user_as_for_pid(pid).ok_or(CowError::InvalidAddress)?;
        let page_addr = VirtAddr::new(align_down(vaddr) as u64);
        let vma_ptr = user_as
            .find_vma(page_addr)
            .ok_or(CowError::InvalidAddress)?;
        // SAFETY: vma_ptr comes from find_vma() of this address space;
        // it points to a VmaDescriptor alive as long as the AS is not destroyed
        // (the AS remains borrowed here via user_as).
        let vma = unsafe { &*vma_ptr };

        let cause = if prot.requires_write() {
            FaultCause::Write
        } else {
            FaultCause::Read
        };

        let needs_fault = user_as.translate(page_addr).is_none()
            || (matches!(cause, FaultCause::Write) && vma.flags.contains(VmaFlags::COW));
        if !needs_fault {
            return Ok(());
        }

        let alloc = UserFaultAllocator { user_as };
        let ctx = FaultContext::new(page_addr, cause, false).with_vma(vma_ptr);
        match handle_page_fault(&ctx, &alloc) {
            FaultResult::Handled => Ok(()),
            FaultResult::Oom { .. } => Err(CowError::OutOfMemory),
            FaultResult::Segfault { .. } | FaultResult::KernelFault { .. } => {
                Err(CowError::InvalidAddress)
            }
        }
    }

    pub fn query_perms_single(pid: u32, vaddr: usize) -> Option<PageProtection> {
        let user_as = user_as_for_pid(pid)?;
        let page_addr = VirtAddr::new(align_down(vaddr) as u64);
        let walker = PageTableWalker::new(user_as.pml4_phys());

        match walker.walk_read(page_addr) {
            WalkResult::Leaf { entry, .. } | WalkResult::HugePage { entry, .. } => {
                let flags = entry.to_page_flags();
                Some(PageProtection {
                    writable: flags.contains(PageFlags::WRITABLE),
                })
            }
            WalkResult::NotMapped => {
                let vma_ptr = user_as.find_vma(page_addr)?;
                // SAFETY: vma_ptr comes from find_vma() of `user_as`; VMA alive
                // as long as the AS borrowed here exists.
                let vma = unsafe { &*vma_ptr };
                Some(PageProtection {
                    writable: vma.flags.contains(VmaFlags::WRITE)
                        || vma.flags.contains(VmaFlags::COW),
                })
            }
            WalkResult::AllocError(_) => None,
        }
    }

    pub fn pin_user_page(pid: u32, vaddr: usize) -> Option<PinnedPage> {
        let user_as = user_as_for_pid(pid)?;
        let page_addr = VirtAddr::new(align_down(vaddr) as u64);
        let phys = user_as.translate(page_addr)?;
        let frame = Frame::containing(phys);
        pin_frame(frame);

        Some(PinnedPage {
            phys: frame.start_address(),
            frame,
        })
    }
}
