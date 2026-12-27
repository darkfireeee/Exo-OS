//! Memory that the kernel gives to a driver and its device.

use alloc::boxed::Box;

use crate::memory::dma::core::mapping::IOVA_ALLOCATOR;
use crate::memory::dma::core::types::{
    DmaDirection, DmaError, DmaMapFlags, IommuDomainId, IovaAddr,
};
use crate::memory::virt::{shootdown_user, TlbFlushType, VmaBacking, VmaDescriptor, VmaFlags};
use crate::memory::{alloc_pages, free_pages, AllocFlags, Frame, PageFlags, PhysAddr, VirtAddr};

use super::PAGE_SIZE;
use super::map::MAX_DMA_BYTES;
use super::mmio::rollback_mmio_pages;
use super::pages::UserFaultAllocator;
use super::records::{DMA_ALLOC_TABLE, DmaAllocRecord, align_up, user_as_for_pid};

pub(super) fn dma_alloc_page_flags() -> PageFlags {
    // Pinned: what takes a program's pages away (`munmap`, `fork`, `exec`, its end) leaves these to the kernel.
    PageFlags::PRESENT | PageFlags::WRITABLE | PageFlags::USER | PageFlags::NO_EXECUTE | PageFlags::PINNED
}

fn dma_alloc_vma_flags() -> VmaFlags {
    VmaFlags::READ | VmaFlags::WRITE | VmaFlags::LOCKED | VmaFlags::DONTCOPY | VmaFlags::DONTEXPAND
}

fn map_dma_alloc_into_user(pid: u32, frame: Frame, size: usize) -> Result<(u64, usize), DmaError> {
    let user_as = user_as_for_pid(pid).ok_or(DmaError::InvalidParams)?;
    let map_size = align_up(size);
    let Some(map_base) = user_as.find_free_gap(map_size, None) else {
        return Err(DmaError::OutOfMemory);
    };

    let page_flags = dma_alloc_page_flags();
    let alloc = UserFaultAllocator { user_as };
    let mapped_pages = map_size / PAGE_SIZE;

    for page_idx in 0..mapped_pages {
        let virt = VirtAddr::new(map_base.as_u64() + (page_idx * PAGE_SIZE) as u64);
        let phys = PhysAddr::new(frame.start_address().as_u64() + (page_idx * PAGE_SIZE) as u64);
        // SAFETY: `virt` is in a reserved free VMA gap (find_free_gap); `phys`
        // belongs to the allocated DMA frame. map_page inserts the PTE via `alloc`.
        if unsafe { user_as.map_page(virt, Frame::containing(phys), page_flags, &alloc) }.is_err() {
            rollback_mmio_pages(user_as, map_base, page_idx);
            return Err(DmaError::OutOfMemory);
        }
    }

    let vma = Box::new(VmaDescriptor::new(
        map_base,
        VirtAddr::new(map_base.as_u64() + map_size as u64),
        dma_alloc_vma_flags(),
        page_flags,
        VmaBacking::Direct,
    ));
    let vma_ptr = Box::into_raw(vma);
    // SAFETY: vma_ptr is a fresh Box::into_raw (unique, valid). insert_vma
    // takes ownership of the pointer on success.
    if !unsafe { user_as.insert_vma(vma_ptr) } {
        rollback_mmio_pages(user_as, map_base, mapped_pages);
        // SAFETY: insert_vma failed and did not take ownership of vma_ptr;
        // we reclaim ownership to free it (no double-free).
        let _ = unsafe { Box::from_raw(vma_ptr) };
        return Err(DmaError::OutOfMemory);
    }

    Ok((map_base.as_u64(), map_size))
}

pub(super) fn unmap_dma_alloc_record(record: &DmaAllocRecord) {
    let Some(user_as) = user_as_for_pid(record.pid) else {
        return;
    };
    let map_base = VirtAddr::new(record.virt);
    let map_size = align_up(record.size);
    // The program may have unmapped it, and put something else there.
    if user_as.with_vma(map_base, |area| area.backing != VmaBacking::Direct) != Some(false) {
        return;
    }
    if let Some(vma_ptr) = user_as.remove_vma(map_base) {
        // SAFETY: remove_vma removed this vma_ptr from the AS and transfers ownership
        // to us; it originated from Box::into_raw — we free it exactly once.
        let _ = unsafe { Box::from_raw(vma_ptr) };
    }
    rollback_mmio_pages(user_as, map_base, map_size / PAGE_SIZE);

    // SAFETY: shootdown_user issues a TLB shootdown IPI to active cores
    // to invalidate TLB entries of the freed DMA pages.
    unsafe {
        shootdown_user(
            user_as.pml4_phys(),
            TlbFlushType::Range {
                start: map_base,
                end: VirtAddr::new(record.virt + map_size as u64),
            },
        );
    }
}

pub(super) fn alloc_flags_from_dma_flags(flags: DmaMapFlags) -> AllocFlags {
    // Always below 4 GiB, whether the driver thinks of it or not: many devices cannot write above, and would
    // silently write somewhere else.
    let reach = if flags.contains(DmaMapFlags::DMA16) { AllocFlags::DMA } else { AllocFlags::DMA32 };
    AllocFlags::ZEROED | reach
}

fn order_for_size(size: usize) -> usize {
    let pages = (size + PAGE_SIZE - 1) / PAGE_SIZE;
    let mut order = 0usize;
    let mut covered_pages = 1usize;

    while covered_pages < pages {
        covered_pages <<= 1;
        order += 1;
    }

    order
}

pub fn revoke_all_alloc_for_pid(pid: u32) -> usize {
    DMA_ALLOC_TABLE.write().revoke_pid(pid)
}

// -----------------------------------------------------------------------------------------
// COMPATIBILITY FUNCTIONS (FOR 0 COMPILE ERRORS)
// -----------------------------------------------------------------------------------------

pub fn sys_dma_alloc_for_pid(
    pid: u32,
    size: usize,
    direction: DmaDirection,
    flags: DmaMapFlags,
    domain: IommuDomainId,
) -> Result<(u64, IovaAddr), DmaError> {
    if size == 0 || size > MAX_DMA_BYTES {
        return Err(DmaError::InvalidParams);
    }

    let order = order_for_size(size);
    let frame =
        alloc_pages(order, alloc_flags_from_dma_flags(flags)).map_err(|_| DmaError::OutOfMemory)?;
    let phys = frame.start_address();
    let (virt, _) = match map_dma_alloc_into_user(pid, frame, size) {
        Ok(mapping) => mapping,
        Err(err) => {
            let _ = free_pages(frame, order);
            return Err(err);
        }
    };

    // A Translated domain gives addresses of its own, which only mean something if a hardware IOMMU
    // walks its SLPT. The NIC domain always gets a software SLPT
    // (exoseal::ensure_nic_translated_domain_for_bdf): without VT-d the mapping is therefore passthrough
    // (IOVA == phys); sys_dma_alloc refuses it for network callers under `strict_net_dma`.
    // Everybody else has a Confined domain, with physical addresses in every case.
    let vtd = &crate::memory::dma::iommu::intel_vtd::INTEL_VTD;
    let hw_iommu = vtd.is_initialized() && vtd.unit_count() > 0;
    let is_ready = crate::memory::dma::iommu::IOMMU_DOMAINS
        .with_domain(domain, |d| {
            use crate::memory::dma::iommu::DomainType;
            d.domain_type == DomainType::Confined
                || hw_iommu && d.is_active() && d.domain_type == DomainType::Translated && d.page_table_phys().is_some()
        })
        .unwrap_or(false);
    let map_flags = if is_ready { flags } else { flags | DmaMapFlags::BYPASS_IOMMU };
    match IOVA_ALLOCATOR.map(phys, size, direction, map_flags, domain) {
        Ok(iova) => {
            let record = DmaAllocRecord {
                pid,
                domain,
                iova,
                virt,
                size,
                frame,
                order,
            };
            if let Err(err) = DMA_ALLOC_TABLE.write().insert(record) {
                unmap_dma_alloc_record(&record);
                let _ = IOVA_ALLOCATOR.unmap(iova, domain);
                let _ = free_pages(frame, order);
                return Err(err);
            }
            Ok((virt, iova))
        }
        Err(err) => {
            let record = DmaAllocRecord {
                pid,
                domain,
                iova: IovaAddr::zero(),
                virt,
                size,
                frame,
                order,
            };
            unmap_dma_alloc_record(&record);
            let _ = free_pages(frame, order);
            Err(err)
        }
    }
}

pub fn sys_dma_free_for_pid(
    pid: u32,
    iova: IovaAddr,
    domain: IommuDomainId,
) -> Result<(), DmaError> {
    let Some(record) = DMA_ALLOC_TABLE.write().remove(pid, iova, domain) else {
        return Err(DmaError::InvalidParams);
    };

    unmap_dma_alloc_record(&record);
    IOVA_ALLOCATOR.unmap(record.iova, record.domain)?;
    let _ = free_pages(record.frame, record.order);
    Ok(())
}
