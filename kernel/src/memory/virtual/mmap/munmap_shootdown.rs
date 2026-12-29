//! `munmap` and batched synchronous SMP TLB shootdown + frame reclaim.


use crate::memory::core::{VirtAddr, PAGE_SIZE};
use crate::memory::virt::address_space::UserAddressSpace;
use crate::memory::virt::vma::{SharedPages, VmaBacking};

use super::{get_current_user_as, MmapError};

/// What a table of pages covers.
const TABLE: u64 = 1 << 21;

/// Where to stop, before `end`, to let others in: after two tables of pages. What was reserved and never used has no
/// table, and costs nothing.
pub(super) fn end_of_piece(user_as: &UserAddressSpace, from: u64, end: u64) -> u64 {
    const TABLES: usize = 2;
    /// Steps over what has no table.
    const STEPS: usize = 1024;
    let _tables = user_as.lock_pt();
    let walker = crate::memory::virt::page_table::PageTableWalker::new(user_as.pml4_phys());
    let (mut cursor, mut found) = (from, 0);
    for _ in 0..STEPS {
        if cursor >= end || found == TABLES {
            break;
        }
        let next = walker.next_table(VirtAddr::new(cursor));
        if next == cursor {
            found += 1;
            cursor = (cursor / TABLE + 1) * TABLE;
        } else {
            cursor = next;
        }
    }
    cursor.min(end)
}

/// Unmaps the virtual region `[addr, addr + align_up(len))` in the current process.
pub fn do_munmap(addr: u64, len: usize) -> Result<(), MmapError> {
    let user_as_ptr = get_current_user_as().ok_or(MmapError::NoAddressSpace)?;
    let user_as: &UserAddressSpace = unsafe { &*user_as_ptr };
    do_munmap_range_in_as(user_as, addr, len)
}

/// [`do_munmap`], that calls `pause` between two pieces. Only for a program that asks for nothing else: another thread
/// may get the addresses of a piece as soon as it is gone.
pub fn do_munmap_in_pieces(addr: u64, len: usize, pause: &dyn Fn()) -> Result<(), MmapError> {
    let user_as = get_current_user_as().ok_or(MmapError::NoAddressSpace)?;
    // SAFETY: that of the current process, which lives as long as the system call.
    unmap_range(unsafe { &*user_as }, addr, len, pause)
}

/// Unmaps `[addr, addr + align_up(len))` in an explicit address space,
/// splitting partial VMAs and unmapping across multiple VMAs cleanly.
pub fn do_munmap_range_in_as(
    user_as: &UserAddressSpace,
    addr: u64,
    len: usize,
) -> Result<(), MmapError> {
    unmap_range(user_as, addr, len, &|| ())
}

fn unmap_range(user_as: &UserAddressSpace, addr: u64, len: usize, pause: &dyn Fn()) -> Result<(), MmapError> {
    if addr < PAGE_SIZE as u64 || !addr.is_multiple_of(PAGE_SIZE as u64) {
        return Err(MmapError::InvalidAddress);
    }
    if len == 0 {
        return Err(MmapError::InvalidLength);
    }
    let len_aligned = len
        .checked_add(PAGE_SIZE - 1)
        .ok_or(MmapError::InvalidLength)?
        & !(PAGE_SIZE - 1);
    let end_raw = addr
        .checked_add(len_aligned as u64)
        .ok_or(MmapError::InvalidLength)?;
    if end_raw > crate::memory::core::layout::USER_END.as_u64() {
        return Err(MmapError::InvalidAddress);
    }

    let mut cursor = addr;
    while cursor < end_raw {
        let piece = end_of_piece(user_as, cursor, end_raw);
        while cursor < piece {
            match user_as.unmap_vma_range_next(VirtAddr::new(cursor), VirtAddr::new(piece)) {
                Ok(Some(removed)) => {
                    unmap_and_shootdown_range(user_as, removed.start, removed.end, removed.backing);
                    user_as.has_left();
                    cursor = removed.end.as_u64();
                    if let Some(pages) = removed.pages {
                        SharedPages::leave(pages, pause);
                    }
                }
                Ok(None) => cursor = piece,
                Err(_) => return Err(MmapError::AllocFailed),
            }
        }
        pause();
    }
    Ok(())
}

/// Ends what a fault of the kernel has cut in [`unmap_range`]. Those of its pages that were out of the tables are lost.
///
/// The processor must be alone in the kernel.
pub fn end_of_munmap(user_as: &UserAddressSpace) {
    let Some((start, end, are_own)) = user_as.is_leaving() else { return };
    unmap_and_shootdown_range(user_as, start, end, if are_own { VmaBacking::Anonymous } else { VmaBacking::Shared });
    // The other processors may still have the addresses of those that were lost.
    // SAFETY: as in `unmap_and_shootdown_range`.
    unsafe { crate::memory::virt::shootdown_user(user_as.pml4_phys(), crate::memory::virt::TlbFlushType::All) };
    user_as.has_left();
}

/// Takes the pages of the range away. Those that only this program had go back to the machine.
pub(super) fn unmap_and_shootdown_range(
    user_as: &UserAddressSpace,
    range_start: VirtAddr,
    range_end: VirtAddr,
    vma_backing: VmaBacking,
) {
    const BATCH: usize = 64; // 64 × 4 KiB = 256 KiB per batch

    let mut cursor = range_start.as_u64();
    while cursor < range_end.as_u64() {
        let mut frames = [crate::memory::core::types::Frame::containing(
            crate::memory::core::types::PhysAddr::new(0),
        ); BATCH];
        let mut pinned = [false; BATCH];
        let mut count = 0usize;
        let first = cursor;

        {
            let _pt_guard = user_as.lock_pt();
            let walker =
                crate::memory::virt::page_table::PageTableWalker::new(user_as.pml4_phys());

            let mut is_used = false;
            while cursor < range_end.as_u64() && count < BATCH {
                let va = VirtAddr::new(cursor);
                if !is_used || cursor.is_multiple_of(TABLE) {
                    // A program may reserve far more than it uses, and the whole machine waits for this.
                    let next = walker.next_used(va).min(range_end.as_u64());
                    if next > cursor {
                        cursor = next;
                        continue;
                    }
                }
                let is_pinned = crate::memory::virt::page_table::PageTableEntry::from_raw(
                    walker.read_pte_raw(va),
                )
                .is_pinned();
                let frame = unsafe { user_as.unmap_page(va) };
                // Where one is used, the next one often is.
                is_used = frame.is_some();
                if let Some(f) = frame {
                    frames[count] = f;
                    pinned[count] = is_pinned;
                    count += 1;
                }
                cursor += PAGE_SIZE as u64;
            }

            if count == 0 {
                continue;
            }

            // Pages without a frame are counted neither in `count` nor here: all that was looked at.
            let batch_start = VirtAddr::new(first);
            let batch_end = VirtAddr::new(cursor);
            #[cfg(target_arch = "x86_64")]
            crate::arch::x86_64::exceptions::page_fault::sync_kpti_user_mappings(user_as.pml4_phys().as_u64());
            unsafe {
                crate::memory::virt::shootdown_user(
                    user_as.pml4_phys(),
                    crate::memory::virt::TlbFlushType::Range {
                        start: batch_start,
                        end: batch_end,
                    },
                );
            }
        }

        // Each program has its own pages of what it runs (`File`).
        if matches!(vma_backing, VmaBacking::Anonymous | VmaBacking::File) {
            for i in 0..count {
                if pinned[i] {
                    continue;
                }
                let remaining = crate::memory::cow::tracker::COW_TRACKER.dec(frames[i]);
                if remaining == 0 || remaining == u32::MAX {
                    let _ = crate::memory::physical::allocator::buddy::free_page(frames[i]);
                }
            }
        }
    }
}
