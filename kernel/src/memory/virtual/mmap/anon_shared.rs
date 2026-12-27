//! Anonymous, shared-frame, and cross-address-space `mmap` operations.

use alloc::boxed::Box;
use alloc::sync::Arc;
use core::sync::atomic::Ordering;

use crate::memory::core::{AllocFlags, PageFlags, VirtAddr, PAGE_SIZE};
use crate::memory::physical::allocator::buddy;
use crate::memory::virt::address_space::UserAddressSpace;
use crate::memory::virt::vma::{FilePage, FilePages, VmaBacking, VmaDescriptor, VmaFlags};

use super::munmap_shootdown::do_munmap_range_in_as;
use super::{
    get_current_user_as, prot_to_page_flags, prot_to_vma_flags, record_exec_mapping_denied,
    rollback_shm_into_process, room_for_areas, shared_vma_flags, validate_prot, MmapError,
    PtAllocOnly, MAP_FIXED, MAP_FIXED_NOREPLACE, MAP_SHARED, PROT_EXEC, PROT_WRITE,
};

pub(super) fn resolve_mmap_range(
    user_as: &UserAddressSpace,
    addr: u64,
    len_aligned: usize,
    flags: u32,
) -> Result<(VirtAddr, VirtAddr), MmapError> {
    let fixed = (flags & (MAP_FIXED | MAP_FIXED_NOREPLACE)) != 0;
    let base = if fixed {
        if addr == 0 || !addr.is_multiple_of(PAGE_SIZE as u64) {
            return Err(MmapError::InvalidAddress);
        }
        VirtAddr::new(addr)
    } else {
        let hint = (addr != 0).then_some(VirtAddr::new(addr));
        user_as
            .find_free_gap(len_aligned, hint)
            .ok_or(MmapError::OutOfVirtualMemory)?
    };

    let end_raw = base
        .as_u64()
        .checked_add(len_aligned as u64)
        .ok_or(MmapError::OutOfVirtualMemory)?;
    if base.as_u64() < PAGE_SIZE as u64 || end_raw > crate::memory::core::layout::USER_END.as_u64() {
        return Err(MmapError::InvalidAddress);
    }
    Ok((base, VirtAddr::new(end_raw)))
}

pub(super) fn insert_vma_replacing_fixed(
    user_as: &UserAddressSpace,
    start: VirtAddr,
    len_aligned: usize,
    flags: u32,
    vma_ptr: *mut VmaDescriptor,
) -> Result<(), MmapError> {
    let replace_fixed = (flags & MAP_FIXED != 0) && (flags & MAP_FIXED_NOREPLACE == 0);
    if !replace_fixed {
        if unsafe { user_as.insert_vma(vma_ptr) } {
            return Ok(());
        }
        let _ = unsafe { Box::from_raw(vma_ptr) };
        return Err(if flags & MAP_FIXED_NOREPLACE != 0 {
            MmapError::Exists
        } else {
            MmapError::InvalidAddress
        });
    }

    for _attempt in 0..4 {
        if let Err(err) = do_munmap_range_in_as(user_as, start.as_u64(), len_aligned) {
            let _ = unsafe { Box::from_raw(vma_ptr) };
            return Err(err);
        }
        if unsafe { user_as.insert_vma(vma_ptr) } {
            return Ok(());
        }
    }
    let _ = unsafe { Box::from_raw(vma_ptr) };
    Err(MmapError::InvalidAddress)
}

/// Maps a memory region in the current user address space.
pub fn do_mmap(
    addr: u64,
    len: usize,
    prot: u32,
    flags: u32,
    _fd: i32,
    _off: u64,
) -> Result<usize, MmapError> {
    let user_as_ptr = get_current_user_as().ok_or(MmapError::NoAddressSpace)?;
    let user_as: &UserAddressSpace = unsafe { &*user_as_ptr };
    room_for_areas(user_as, len as u64)?;
    do_mmap_in_as(user_as, addr, len, prot, flags)
}

/// Explicit variant for Ring1 servers authorized to manage a target AS. Shared memory has all its pages at once:
/// the servers read them through the tables of the target.
pub fn do_mmap_for_server(
    user_as: &UserAddressSpace,
    addr: u64,
    len: usize,
    prot: u32,
    flags: u32,
    mark: VmaFlags,
) -> Result<usize, MmapError> {
    let start = do_mmap_in_as(user_as, addr, len, prot, flags)?;
    if !user_as.set_vma_flags(VirtAddr::new(start as u64), mark) {
        return Err(MmapError::NotMapped);
    }
    if flags & MAP_SHARED != 0 {
        let end = VirtAddr::new(start as u64 + (len as u64).next_multiple_of(PAGE_SIZE as u64));
        if let Err(error) = show_shared_pages(user_as, VirtAddr::new(start as u64), end) {
            let _ = do_munmap_range_in_as(user_as, start as u64, len);
            return Err(error);
        }
    }
    Ok(start)
}

/// Puts the pages of the shared areas of `start..end` in the tables.
fn show_shared_pages(user_as: &UserAddressSpace, start: VirtAddr, end: VirtAddr) -> Result<(), MmapError> {
    let mut cursor = start;
    while cursor < end {
        let (to, offset, page_flags, pages) = user_as
            .with_vma(cursor, |vma| (vma.end.min(end), vma.offset_of(cursor), vma.page_flags, vma.pages.clone()))
            .ok_or(MmapError::NotMapped)?;
        let file = user_as.with_vma(cursor, |vma| vma.file.clone()).flatten();
        // The last pages belong to the kernel.
        let give = || {
            crate::process::oom::page_for_system_call()
                .then(|| buddy::alloc_pages(0, AllocFlags::ZEROED).ok())
                .flatten()
        };
        for page in 0..(to.as_u64() - cursor.as_u64()) / PAGE_SIZE as u64 {
            let at = VirtAddr::new(cursor.as_u64() + page * PAGE_SIZE as u64);
            if user_as.translate(at).is_some() {
                continue;
            }
            let in_object = offset + page * PAGE_SIZE as u64;
            let frame = match (&pages, &file) {
                (Some(pages), _) => pages.page(in_object / PAGE_SIZE as u64, give),
                (None, Some(file)) => match file.shared_page(in_object, &give) {
                    FilePage::Here(frame) => Some(frame),
                    // Past the end of the file: there is nothing to show.
                    FilePage::PastTheEnd => continue,
                    FilePage::NoMemory => None,
                },
                (None, None) => continue,
            };
            let frame = frame.ok_or(MmapError::AllocFailed)?;
            // SAFETY: inside an area of this program, whose pages these are.
            unsafe { user_as.map_page(at, frame, page_flags, &PtAllocOnly) }.map_err(|_| MmapError::AllocFailed)?;
        }
        cursor = to;
    }
    Ok(())
}

fn do_mmap_in_as(
    user_as: &UserAddressSpace,
    addr: u64,
    len: usize,
    prot: u32,
    flags: u32,
) -> Result<usize, MmapError> {
    if len == 0 {
        return Err(MmapError::InvalidLength);
    }
    validate_prot(prot)?;
    if (prot & PROT_EXEC) != 0 {
        record_exec_mapping_denied(1, addr);
        return Err(MmapError::PermissionDenied);
    }

    let len_aligned = len
        .checked_add(PAGE_SIZE - 1)
        .ok_or(MmapError::InvalidLength)?
        & !(PAGE_SIZE - 1);

    user_as.stats.mmap_calls.fetch_add(1, Ordering::Relaxed);

    let (start, end) = resolve_mmap_range(user_as, addr, len_aligned, flags)?;

    let is_shared = flags & MAP_SHARED != 0;
    let page_flags = if is_shared {
        prot_to_page_flags(prot) | PageFlags::PINNED
    } else {
        prot_to_page_flags(prot)
    };
    let vma_flags = if is_shared {
        shared_vma_flags(prot, flags, true)
    } else {
        prot_to_vma_flags(prot, flags)
    } | VmaFlags::ANONYMOUS;
    let backing = if is_shared {
        VmaBacking::Shared
    } else {
        VmaBacking::Anonymous
    };

    let mut vma = Box::new(VmaDescriptor::new(start, end, vma_flags, page_flags, backing));
    // Taken at the first use, by any of those who share them.
    vma.pages = is_shared.then(Arc::default);
    insert_vma_replacing_fixed(user_as, start, len_aligned, flags, Box::into_raw(vma))?;

    Ok(start.as_u64() as usize)
}

/// Maps a file or a `memfd` shared into the current user address space. `frames`: its first pages; the others
/// come from `file` when they are touched. `may_write`: the process may write to the object.
pub fn do_mmap_shared_frames(
    addr: u64,
    len: usize,
    prot: u32,
    flags: u32,
    frames: &[crate::memory::core::Frame],
    file: Arc<dyn FilePages>,
    may_write: bool,
) -> Result<usize, MmapError> {
    if len == 0 {
        return Err(MmapError::InvalidLength);
    }
    if prot & PROT_WRITE != 0 && !may_write {
        return Err(MmapError::PermissionDenied);
    }
    validate_prot(prot)?;

    let user_as_ptr = get_current_user_as().ok_or(MmapError::NoAddressSpace)?;
    let user_as: &UserAddressSpace = unsafe { &*user_as_ptr };

    let len_aligned = len
        .checked_add(PAGE_SIZE - 1)
        .ok_or(MmapError::InvalidLength)?
        & !(PAGE_SIZE - 1);
    let n_pages = len_aligned / PAGE_SIZE;
    room_for_areas(user_as, len_aligned as u64)?;
    let (start, end) = resolve_mmap_range(user_as, addr, len_aligned, flags)?;

    let page_flags = prot_to_page_flags(prot) | PageFlags::PINNED;
    let vma_flags = shared_vma_flags(prot, flags, may_write);

    let mut vma = Box::new(VmaDescriptor::new(
        start,
        end,
        vma_flags,
        page_flags,
        VmaBacking::Shared,
    ));
    // Its pages stay as long as an area keeps this.
    vma.file = Some(file);
    let vma_ptr = Box::into_raw(vma);
    insert_vma_replacing_fixed(user_as, start, len_aligned, flags, vma_ptr)?;

    let pt_alloc = PtAllocOnly;
    for (i, &frame) in frames.iter().take(n_pages).enumerate() {
        let virt = VirtAddr::new(start.as_u64() + (i * PAGE_SIZE) as u64);
        if unsafe { user_as.map_page(virt, frame, page_flags, &pt_alloc) }.is_err() {
            rollback_shm_into_process(user_as, start, i);
            return Err(MmapError::AllocFailed);
        }
    }

    Ok(start.as_u64() as usize)
}

/// Shares an already-mapped shared physical range `[src_addr, src_addr + align_up(len))`
/// from `src_as` into `dst_as`, placing it at `dst_hint` (or choosing a free gap if `0`).
pub fn do_share_range_between_as(
    src_as: &UserAddressSpace,
    src_addr: u64,
    dst_as: &UserAddressSpace,
    dst_hint: u64,
    len: usize,
    prot: u32,
    mark: VmaFlags,
) -> Result<usize, MmapError> {
    if len == 0 {
        return Err(MmapError::InvalidLength);
    }
    validate_prot(prot)?;
    if src_addr < PAGE_SIZE as u64 || !src_addr.is_multiple_of(PAGE_SIZE as u64) {
        return Err(MmapError::InvalidAddress);
    }
    let len_aligned = len
        .checked_add(PAGE_SIZE - 1)
        .ok_or(MmapError::InvalidLength)?
        & !(PAGE_SIZE - 1);
    let src_end_raw = src_addr
        .checked_add(len_aligned as u64)
        .ok_or(MmapError::InvalidLength)?;
    let user_end = crate::memory::core::layout::USER_END.as_u64();
    if src_end_raw > user_end {
        return Err(MmapError::InvalidAddress);
    }

    let (src_start, src_end) = (VirtAddr::new(src_addr), VirtAddr::new(src_end_raw));
    if !src_as.verify_vma_range_covered(src_start, src_end) {
        return Err(MmapError::NotMapped);
    }
    // Only shared memory: the memory of a device, pinned too, stays with its driver.
    if !src_as.every_vma_in(src_start, src_end, |vma| vma.backing == VmaBacking::Shared) {
        return Err(MmapError::PermissionDenied);
    }
    // Nobody can give a right to write that the source does not have.
    let writable = prot & PROT_WRITE != 0;
    let may_write = |vma: &VmaDescriptor| vma.flags.contains(VmaFlags::MAY_WRITE);
    if writable && !src_as.every_vma_in(src_start, src_end, may_write) {
        return Err(MmapError::PermissionDenied);
    }
    let changeable = |vma: &VmaDescriptor| !vma.flags.contains(VmaFlags::NEVER_WRITE);
    let changeable = src_as.every_vma_in(src_start, src_end, changeable);

    let dst_start = if dst_hint != 0 {
        if dst_hint < PAGE_SIZE as u64 || !dst_hint.is_multiple_of(PAGE_SIZE as u64) {
            return Err(MmapError::InvalidAddress);
        }
        VirtAddr::new(dst_hint)
    } else {
        dst_as
            .find_free_gap(len_aligned, None)
            .ok_or(MmapError::OutOfVirtualMemory)?
    };
    let dst_end_raw = dst_start
        .as_u64()
        .checked_add(len_aligned as u64)
        .ok_or(MmapError::OutOfVirtualMemory)?;
    if dst_start.as_u64() < PAGE_SIZE as u64 || dst_end_raw > user_end {
        return Err(MmapError::InvalidAddress);
    }

    let page_flags = prot_to_page_flags(prot) | PageFlags::PINNED;
    let vma_flags = if writable || !changeable {
        shared_vma_flags(prot, MAP_SHARED, writable)
    } else {
        // Read-only for now: the memory server may change it, not the process.
        prot_to_vma_flags(prot, MAP_SHARED) | VmaFlags::SHARED
    };
    let vma_flags = vma_flags | mark;
    show_shared_pages(src_as, src_start, src_end)?;
    // One area for each of the source: every one keeps the pages that it shows.
    let mut cursor = src_start;
    while cursor < src_end {
        let place = |at: VirtAddr| VirtAddr::new(dst_start.as_u64() + (at.as_u64() - src_start.as_u64()));
        let area = src_as.with_vma(cursor, |source| {
            let to = source.end.min(src_end);
            let mut vma = VmaDescriptor::new(place(cursor), place(to), vma_flags, page_flags, VmaBacking::Shared);
            vma.file_offset = source.offset_of(cursor);
            vma.pages.clone_from(&source.pages);
            vma.file.clone_from(&source.file);
            (to, vma)
        });
        let Some((to, vma)) = area else {
            let _ = do_munmap_range_in_as(dst_as, dst_start.as_u64(), len_aligned);
            return Err(MmapError::NotMapped);
        };
        let vma = Box::into_raw(Box::new(vma));
        // SAFETY: a new area, that the tree takes.
        if !unsafe { dst_as.insert_vma(vma) } {
            // SAFETY: the tree did not take it.
            drop(unsafe { Box::from_raw(vma) });
            if cursor > src_start {
                let _ = do_munmap_range_in_as(dst_as, dst_start.as_u64(), (cursor.as_u64() - src_start.as_u64()) as usize);
            }
            return Err(MmapError::InvalidAddress);
        }
        cursor = to;
    }

    if let Err(error) = show_the_same_pages(src_as, src_start, dst_as, dst_start, len_aligned / PAGE_SIZE, page_flags) {
        let _ = do_munmap_range_in_as(dst_as, dst_start.as_u64(), len_aligned);
        return Err(error);
    }
    Ok(dst_start.as_u64() as usize)
}

/// Copies the entries of shared pages from the tables of `src_as` to those of `dst_as`.
fn show_the_same_pages(
    src_as: &UserAddressSpace,
    src_start: VirtAddr,
    dst_as: &UserAddressSpace,
    dst_start: VirtAddr,
    n_pages: usize,
    page_flags: PageFlags,
) -> Result<(), MmapError> {
    use crate::memory::virt::page_table::{PageTableEntry, PageTableWalker};
    // Always in the same order.
    let _locks = if core::ptr::eq(src_as, dst_as) {
        (Some(src_as.lock_pt()), None)
    } else if src_as.pid <= dst_as.pid {
        (Some(src_as.lock_pt()), Some(dst_as.lock_pt()))
    } else {
        let destination = dst_as.lock_pt();
        (Some(src_as.lock_pt()), Some(destination))
    };
    let walker = PageTableWalker::new(src_as.pml4_phys());
    for offset in (0..n_pages).map(|page| (page * PAGE_SIZE) as u64) {
        let entry = PageTableEntry::from_raw(walker.read_pte_raw(VirtAddr::new(src_start.as_u64() + offset)));
        if !entry.is_present() || !entry.is_user() || !entry.is_pinned() {
            return Err(MmapError::PermissionDenied);
        }
        let frame = entry.frame().ok_or(MmapError::NotMapped)?;
        // SAFETY: inside the areas that were just made for these pages.
        unsafe { dst_as.map_page(VirtAddr::new(dst_start.as_u64() + offset), frame, page_flags, &PtAllocOnly) }
            .map_err(|_| MmapError::AllocFailed)?;
    }
    Ok(())
}
