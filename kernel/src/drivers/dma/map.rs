//! Memory of a driver that its device may reach.

use alloc::vec::Vec;

use crate::memory::core::layout::USER_END;

use crate::memory::dma::core::mapping::IOVA_ALLOCATOR;
use crate::memory::dma::core::types::{
    DmaDirection, DmaError, DmaMapFlags, IommuDomainId, IovaAddr,
};

use super::PAGE_SIZE;
use super::pages::page_tables;
use super::records::{
    CowError, DMA_ALLOC_TABLE, DMA_IOVA_SERIALIZER, DMA_MAP_TABLE, DmaRecord, PageProtection,
    PinnedPage, align_down, rollback_pinned_pages,
};

/// Largest memory that one call gives to a device.
pub const MAX_DMA_BYTES: usize = 64 << 20;

/// The pages of `[vaddr, vaddr + size)`: the address of the first one, and how many.
/// Only memory of a program: the upper half, that every table of pages has too, is the kernel.
pub(super) fn user_pages(vaddr: usize, size: usize) -> Result<(usize, usize), DmaError> {
    let end = vaddr.checked_add(size).filter(|&end| end as u64 <= USER_END.as_u64());
    let first = align_down(vaddr);
    match end {
        Some(end) if size != 0 && size <= MAX_DMA_BYTES && first >= PAGE_SIZE => {
            Ok((first, end.div_ceil(PAGE_SIZE) - first / PAGE_SIZE))
        }
        _ => Err(DmaError::InvalidParams),
    }
}

/// Maps a user virtual range into DMA/IOMMU space.
/// Mandatory FIX-68: Copy-On-Write (COW) resolution before permissions check.
pub fn sys_dma_map(
    pid: u32,
    vaddr: usize,
    size: usize,
    dir: DmaDirection,
    domain_id: IommuDomainId,
) -> Result<IovaAddr, DmaError> {
    let (first, page_count) = user_pages(vaddr, size)?;
    let mut pinned: Vec<PinnedPage> = Vec::new();
    pinned.try_reserve_exact(page_count).map_err(|_| DmaError::OutOfMemory)?;

    for i in 0..page_count {
        let vpage = first + i * PAGE_SIZE;

        // Step 1: COW BEFORE query_perms (mandatory FIX-68)
        if matches!(dir, DmaDirection::FromDevice | DmaDirection::Bidirection) {
            page_tables::resolve_cow_or_fault(pid, vpage, PageProtection::WRITE).map_err(|e| {
                rollback_pinned_pages(&pinned);
                match e {
                    CowError::OutOfMemory => DmaError::OutOfMemory,
                    _ => DmaError::InvalidParams,
                }
            })?;
        }

        // Step 2: Check permissions AFTER COW
        let perms = page_tables::query_perms_single(pid, vpage).ok_or_else(|| {
            rollback_pinned_pages(&pinned);
            DmaError::InvalidParams
        })?;

        if matches!(dir, DmaDirection::FromDevice | DmaDirection::Bidirection)
            && !perms.is_writable()
        {
            rollback_pinned_pages(&pinned);
            return Err(DmaError::IommuFault);
        }

        // Step 3: Pin page (prevents swapping during DMA)
        let p = page_tables::pin_user_page(pid, vpage).ok_or_else(|| {
            rollback_pinned_pages(&pinned);
            DmaError::InvalidParams
        })?;
        pinned.push(p);
    }

    // Steps 4-5: Allocate contiguous IOVAs and register each pinned page.
    let _iova_guard = DMA_IOVA_SERIALIZER.lock();
    let mut mapped_count = 0usize;
    let mut iova_base = IovaAddr::zero();

    for (idx, pinned_page) in pinned.iter().enumerate() {
        let mapped_iova = match IOVA_ALLOCATOR.map(
            pinned_page.phys,
            PAGE_SIZE,
            dir,
            DmaMapFlags::NONE,
            domain_id,
        ) {
            Ok(iova) => iova,
            Err(err) => {
                for rollback_idx in 0..mapped_count {
                    let rollback_iova =
                        IovaAddr(iova_base.as_u64() + (rollback_idx * PAGE_SIZE) as u64);
                    let _ = IOVA_ALLOCATOR.unmap(rollback_iova, domain_id);
                }
                rollback_pinned_pages(&pinned);
                return Err(err);
            }
        };

        if idx == 0 {
            iova_base = mapped_iova;
        } else if mapped_iova.as_u64() != iova_base.as_u64() + (idx * PAGE_SIZE) as u64 {
            let _ = IOVA_ALLOCATOR.unmap(mapped_iova, domain_id);
            for rollback_idx in 0..mapped_count {
                let rollback_iova =
                    IovaAddr(iova_base.as_u64() + (rollback_idx * PAGE_SIZE) as u64);
                let _ = IOVA_ALLOCATOR.unmap(rollback_iova, domain_id);
            }
            rollback_pinned_pages(&pinned);
            return Err(DmaError::OutOfMemory);
        }

        mapped_count += 1;
    }

    DMA_MAP_TABLE.write().push(DmaRecord {
        pid,
        domain: domain_id,
        iova_base,
        pinned_pages: pinned,
        size: page_count * PAGE_SIZE,
    });

    Ok(iova_base)
}

pub fn sys_dma_unmap(iova: IovaAddr, domain: IommuDomainId) -> Result<(), DmaError> {
    let mut table = DMA_MAP_TABLE.write();
    if let Some(pos) = table
        .iter()
        .position(|r| r.iova_base == iova && r.domain == domain)
    {
        let record = table.remove(pos);
        let page_count = (record.size + PAGE_SIZE - 1) / PAGE_SIZE;

        for i in 0..page_count {
            let u_iova = IovaAddr((record.iova_base.as_u64()) + (i * PAGE_SIZE) as u64);
            let _ = IOVA_ALLOCATOR.unmap(u_iova, domain);
        }

        for p in record.pinned_pages {
            p.unpin();
        }
        Ok(())
    } else {
        Err(DmaError::InvalidParams)
    }
}

pub fn revoke_all_map_for_pid(pid: u32) -> usize {
    let mut table = DMA_MAP_TABLE.write();
    let mut i = 0;
    let mut released = 0usize;
    while i < table.len() {
        if table[i].pid == pid {
            let record = table.remove(i);
            let page_count = (record.size + PAGE_SIZE - 1) / PAGE_SIZE;
            for j in 0..page_count {
                let u_iova = IovaAddr((record.iova_base.as_u64()) + (j * PAGE_SIZE) as u64);
                let _ = IOVA_ALLOCATOR.unmap(u_iova, record.domain);
            }
            for p in record.pinned_pages {
                p.unpin();
            }
            released += 1;
        } else {
            i += 1;
        }
    }
    released
}

pub fn sys_dma_sync_for_pid(
    pid: u32,
    iova: IovaAddr,
    size: usize,
    dir: DmaDirection,
) -> Result<(), DmaError> {
    let owned_alloc = DMA_ALLOC_TABLE.read().contains(pid, iova);
    let owned_map = DMA_MAP_TABLE
        .read()
        .iter()
        .any(|record| record.pid == pid && record.iova_base == iova);

    if !owned_alloc && !owned_map {
        return Err(DmaError::InvalidParams);
    }

    match dir {
        DmaDirection::ToDevice => IOVA_ALLOCATOR.sync_for_device(iova, size),
        DmaDirection::FromDevice => IOVA_ALLOCATOR.sync_for_cpu(iova, size),
        DmaDirection::Bidirection => {
            IOVA_ALLOCATOR.sync_for_device(iova, size);
            IOVA_ALLOCATOR.sync_for_cpu(iova, size);
        }
        DmaDirection::None => {}
    }

    Ok(())
}
