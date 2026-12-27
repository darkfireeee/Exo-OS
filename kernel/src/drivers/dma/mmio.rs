//! Registers of a device, in the memory of its driver.

use alloc::boxed::Box;
use alloc::vec::Vec;

use crate::memory::virt::{
    shootdown_user, TlbFlushType, UserAddressSpace, VmaBacking, VmaDescriptor, VmaFlags,
};
use crate::memory::{Frame, PageFlags, PhysAddr, VirtAddr};

use super::super::{device_claims, MmioError};
use super::PAGE_SIZE;
use super::pages::UserFaultAllocator;
use super::records::{
    MMIO_MAP_TABLE, MmioRecord, align_down, align_up, ranges_overlap, user_as_for_pid,
};

pub(super) fn mmio_page_flags_for(phys: PhysAddr, size: usize) -> PageFlags {
    let mut flags = PageFlags::PRESENT
        | PageFlags::WRITABLE
        | PageFlags::USER
        | PageFlags::NO_EXECUTE
        | PageFlags::PINNED;
    // For the display framebuffer, enable Write-Combining (PAT index 7)
    // to dramatically increase display throughput without saturating the QEMU MMIO bus.
    if crate::arch::x86_64::framebuffer_early::user_framebuffer_contains(phys.as_u64(), size as u64) {
        flags |= PageFlags::WRITE_COMBINING;
    } else {
        flags |= PageFlags::NO_CACHE;
    }
    flags
}

fn mmio_vma_flags() -> VmaFlags {
    VmaFlags::READ | VmaFlags::WRITE | VmaFlags::IO | VmaFlags::DONTCOPY | VmaFlags::DONTEXPAND
}

pub(super) fn rollback_mmio_pages(user_as: &UserAddressSpace, map_base: VirtAddr, mapped_pages: usize) {
    for page_idx in 0..mapped_pages {
        let virt = VirtAddr::new(map_base.as_u64() + (page_idx * PAGE_SIZE) as u64);
        // SAFETY: rollback — `virt` is a page previously mapped by this
        // routine in `user_as`; unmap_page removes the corresponding PTE.
        let _ = unsafe { user_as.unmap_page(virt) };
    }
}

fn unmap_mmio_record(record: MmioRecord) {
    let Some(user_as) = user_as_for_pid(record.pid) else {
        return;
    };

    let map_base = VirtAddr::new(record.map_base);
    if user_as.with_vma(map_base, |area| area.backing != VmaBacking::Device) != Some(false) {
        return;
    }
    if let Some(vma_ptr) = user_as.remove_vma(map_base) {
        // SAFETY: remove_vma transfers ownership of vma_ptr (from Box::into_raw)
        // to us; single free.
        let _ = unsafe { Box::from_raw(vma_ptr) };
    }

    for page_idx in 0..(record.map_size / PAGE_SIZE) {
        let virt = VirtAddr::new(record.map_base + (page_idx * PAGE_SIZE) as u64);
        // SAFETY: `virt` is an MMIO page previously mapped by this record;
        // unmap_page removes the PTE from the process address space.
        let _ = unsafe { user_as.unmap_page(virt) };
    }

    // SAFETY: shootdown_user issues a TLB shootdown IPI to `cpu_count` active
    // cores for the unmapped MMIO range; Ring 0, valid virtual range.
    unsafe {
        shootdown_user(
            user_as.pml4_phys(),
            TlbFlushType::Range {
                start: VirtAddr::new(record.map_base),
                end: VirtAddr::new(record.map_base + record.map_size as u64),
            },
        );
    }
}

pub fn sys_mmio_map_for_pid(_pid: u32, _phys: PhysAddr, _size: usize) -> Result<u64, MmioError> {
    let pid = _pid;
    let phys = _phys;
    let size = _size;

    if size == 0 {
        return Err(MmioError::InvalidParams);
    }

    if !device_claims::claim_contains(pid, phys, size) {
        return Err(MmioError::PermissionDenied);
    }

    let user_as = user_as_for_pid(pid).ok_or(MmioError::PermissionDenied)?;
    let offset = (phys.as_u64() as usize) & (PAGE_SIZE - 1);
    let map_phys_base = PhysAddr::new(align_down(phys.as_u64() as usize) as u64);
    let map_size = align_up(size + offset);

    {
        let mmio = MMIO_MAP_TABLE.read();
        if mmio.iter().any(|record| {
            record.pid == pid
                && ranges_overlap(
                    record.phys_base.as_u64() as usize,
                    record.map_size,
                    map_phys_base.as_u64() as usize,
                    map_size,
                )
        }) {
            return Err(MmioError::AlreadyMapped);
        }
    }

    let Some(map_base) = user_as.find_free_gap(map_size, None) else {
        return Err(MmioError::OutOfMemory);
    };

    let page_flags = mmio_page_flags_for(phys, size);
    let mapped_pages = map_size / PAGE_SIZE;
    let alloc = UserFaultAllocator { user_as };

    for page_idx in 0..mapped_pages {
        let virt = VirtAddr::new(map_base.as_u64() + (page_idx * PAGE_SIZE) as u64);
        let phys_page = Frame::containing(PhysAddr::new(
            map_phys_base.as_u64() + (page_idx * PAGE_SIZE) as u64,
        ));

        // `map_base` comes from a free VMA gap; no valid user translation
        // can yet exist for this range. Avoiding an INVLPG per
        // page makes mapping the boot framebuffer (several MiB) feasible.
        // SAFETY: `virt` is in a freshly reserved free VMA gap (no existing
        // user translation), `phys_page` is the target MMIO device page.
        // map_page_unflushed inserts the PTE without INVLPG (batch flush after loop).
        if unsafe { user_as.map_page_unflushed(virt, phys_page, page_flags, &alloc) }.is_err() {
            rollback_mmio_pages(user_as, map_base, page_idx);
            return Err(MmioError::OutOfMemory);
        }
    }
    // PTEs were just created in bulk in the current space. A single local
    // flush avoids stale negative TLB entries without falling back to an
    // INVLPG per page.
    // SAFETY: flush_all() reloads CR3 to purge the local TLB after the bulk
    // mapping of MMIO PTEs. Ring 0, no memory invariant violated.
    unsafe {
        crate::memory::virt::flush_all();
    }

    let vma = Box::new(VmaDescriptor::new(
        map_base,
        VirtAddr::new(map_base.as_u64() + map_size as u64),
        mmio_vma_flags(),
        page_flags,
        VmaBacking::Device,
    ));
    let vma_ptr = Box::into_raw(vma);
    // SAFETY: vma_ptr is a fresh, unique Box::into_raw; insert_vma takes
    // ownership on success.
    if !unsafe { user_as.insert_vma(vma_ptr) } {
        rollback_mmio_pages(user_as, map_base, mapped_pages);
        // SAFETY: insert_vma failed without taking ownership; we reclaim
        // ownership to free it (no double-free).
        let _ = unsafe { Box::from_raw(vma_ptr) };
        return Err(MmioError::AlreadyMapped);
    }

    let virt_base = map_base.as_u64() + offset as u64;
    MMIO_MAP_TABLE.write().push(MmioRecord {
        pid,
        phys_base: map_phys_base,
        size,
        map_base: map_base.as_u64(),
        virt_base,
        map_size,
    });

    Ok(virt_base)
}

pub fn sys_mmio_unmap_for_pid(_pid: u32, _virt_addr: u64, _size: usize) -> Result<(), MmioError> {
    let mut table = MMIO_MAP_TABLE.write();
    let Some(pos) = table.iter().position(|record| {
        record.pid == _pid && record.virt_base == _virt_addr && record.size == _size
    }) else {
        return Err(MmioError::NotMapped);
    };

    let record = table.remove(pos);
    drop(table);
    unmap_mmio_record(record);
    Ok(())
}

pub fn revoke_all_mmio(_pid: u32) {
    let mut table = MMIO_MAP_TABLE.write();
    let mut drained = Vec::new();
    let mut idx = 0usize;

    while idx < table.len() {
        if table[idx].pid == _pid {
            drained.push(table.remove(idx));
        } else {
            idx += 1;
        }
    }
    drop(table);

    for record in drained {
        unmap_mmio_record(record);
    }
}
