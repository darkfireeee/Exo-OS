// kernel/src/memory/virtual/address_space/fork_impl.rs
//
// Implementation of AddressSpaceCloner for user space.
// FIX P0-01: unblocks fork() by cloning address space in CoW.
//
// This implementation:
//   1. Allocates a new PML4 for the child process
//   2. Copies kernel entries (PML4[256:512]) from parent
//   3. Copies userspace pages and marks them CoW
//   4. Provides release primitives for error paths

use crate::memory::core::{AllocError, AllocFlags, Frame, PhysAddr};
use crate::memory::cow::tracker::COW_TRACKER;
use crate::memory::physical::allocator::buddy;
use crate::memory::virt::address_space::tlb::{shootdown_sync, TlbFlushType};
use crate::memory::virt::page_table::builder::PageTableBuilder;
use crate::memory::virt::page_table::walker::FrameAllocatorForWalk;
use crate::memory::virt::page_table::x86_64::{
    phys_to_table_mut, phys_to_table_ref, PageTableEntry,
};
use crate::memory::virt::UserAddressSpace;
use alloc::alloc::{alloc, Layout};
use alloc::boxed::Box;

fn try_box_new<T>(value: T) -> Option<Box<T>> {
    let layout = Layout::new::<T>();
    if layout.size() == 0 {
        return None;
    }

    // SAFETY: `layout` matches T. Null is converted to None, and a non-null
    // allocation is initialized exactly once before Box takes ownership.
    let raw = unsafe { alloc(layout) as *mut T };
    if raw.is_null() {
        return None;
    }
    // SAFETY: `raw` is a unique allocation large enough for T.
    unsafe {
        raw.write(value);
        Some(Box::from_raw(raw))
    }
}

#[inline]
fn track_cow_frame(frame: Frame) -> Result<(), AddrSpaceCloneError> {
    COW_TRACKER
        .try_inc(frame)
        .map(|_| ())
        .map_err(|_| AddrSpaceCloneError::OutOfMemory)
}

struct ForkWalkAllocator;

impl FrameAllocatorForWalk for ForkWalkAllocator {
    fn alloc_frame(&self, flags: AllocFlags) -> Result<Frame, AllocError> {
        buddy::alloc_pages(0, flags)
    }

    fn free_frame(&self, frame: Frame) {
        let _ = buddy::free_pages(frame, 0);
    }
}

/// Result of CoW address space duplication.
pub struct ClonedAddressSpace {
    /// CR3 of the new address space (child).
    pub cr3: u64,
    /// Opaque pointer to the child UserAddressSpace.
    pub addr_space_ptr: usize,
}

/// Error cloning the address space.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AddrSpaceCloneError {
    OutOfMemory,
    InvalidSource,
}

/// Trait injected into process/ to duplicate an address space in CoW.
pub trait AddressSpaceCloner: Send + Sync {
    /// Clones address space referenced by `src_cr3`.
    fn clone_cow(
        &self,
        src_cr3: u64,
        src_space_ptr: usize,
    ) -> Result<ClonedAddressSpace, AddrSpaceCloneError>;

    /// Flushes TLB of an address space after CoW marking.
    fn flush_tlb_after_fork(&self, cr3: u64);

    /// Releases a cloned address space (called on post-clone error).
    fn free_addr_space(&self, addr_space_ptr: usize);
}

pub struct KernelAddressSpaceCloner;

unsafe impl Send for KernelAddressSpaceCloner {}
unsafe impl Sync for KernelAddressSpaceCloner {}

impl AddressSpaceCloner for KernelAddressSpaceCloner {
    fn clone_cow(
        &self,
        src_cr3: u64,
        src_space_ptr: usize,
    ) -> Result<ClonedAddressSpace, AddrSpaceCloneError> {
        if src_cr3 == 0 {
            return Err(AddrSpaceCloneError::InvalidSource);
        }
        let child_pml4_frame = buddy::alloc_pages(0, crate::memory::AllocFlags::ZEROED)
            .map_err(|_| AddrSpaceCloneError::OutOfMemory)?;
        let child_cr3 = child_pml4_frame.start_address().as_u64();
        let child_pml4_phys = PhysAddr::new(child_cr3);

        unsafe {
            let src_pml4 = phys_to_table_ref(PhysAddr::new(src_cr3));
            let dst_pml4 = phys_to_table_mut(child_pml4_phys);
            for i in 256..512 {
                dst_pml4[i] = src_pml4[i];
            }
            if clone_userspace_tables(PhysAddr::new(src_cr3), child_pml4_phys).is_err() {
                free_userspace_tables(child_pml4_phys);
                return Err(AddrSpaceCloneError::OutOfMemory);
            }
            let fork_alloc = ForkWalkAllocator;
            if PageTableBuilder::from_existing(PhysAddr::new(src_cr3), &fork_alloc)
                .remap_low_kernel_identity()
                .is_err()
            {
                free_userspace_tables(child_pml4_phys);
                return Err(AddrSpaceCloneError::OutOfMemory);
            }
            if PageTableBuilder::from_existing(child_pml4_phys, &fork_alloc)
                .remap_low_kernel_identity()
                .is_err()
            {
                free_userspace_tables(child_pml4_phys);
                return Err(AddrSpaceCloneError::OutOfMemory);
            }
        }

        let parent_as = if src_space_ptr != 0 {
            Some(unsafe { &*(src_space_ptr as *const UserAddressSpace) })
        } else {
            None
        };
        if let Some(parent_as) = parent_as {
            parent_as.mark_all_writable_vmas_cow();
        }

        let inherited_heap_start = parent_as
            .map(|parent_as| {
                parent_as
                    .heap_start
                    .load(core::sync::atomic::Ordering::Acquire)
            })
            .unwrap_or(0);
        let inherited_heap_end = parent_as
            .map(|parent_as| {
                parent_as
                    .heap_end
                    .load(core::sync::atomic::Ordering::Acquire)
            })
            .unwrap_or(0);

        let child_as = match try_box_new(UserAddressSpace::new(child_pml4_phys, 0)) {
            Some(addr_space) => addr_space,
            None => {
                unsafe {
                    free_userspace_tables(child_pml4_phys);
                }
                return Err(AddrSpaceCloneError::OutOfMemory);
            }
        };
        if let Some(parent_as) = parent_as {
            if !parent_as.clone_inner_for_fork(&child_as) {
                unsafe {
                    free_userspace_tables(child_pml4_phys);
                }
                return Err(AddrSpaceCloneError::OutOfMemory);
            }
        }
        if inherited_heap_start != 0 || inherited_heap_end != 0 {
            child_as
                .heap_start
                .store(inherited_heap_start, core::sync::atomic::Ordering::Release);
            child_as
                .heap_end
                .store(inherited_heap_end, core::sync::atomic::Ordering::Release);
        }

        Ok(ClonedAddressSpace {
            cr3: child_cr3,
            addr_space_ptr: Box::into_raw(child_as) as usize,
        })
    }

    fn flush_tlb_after_fork(&self, _parent_cr3: u64) {
        unsafe {
            shootdown_sync(
                TlbFlushType::All,
                crate::arch::x86_64::smp::percpu::cpu_count(),
            );
        }
    }

    fn free_addr_space(&self, addr_space_ptr: usize) {
        if addr_space_ptr == 0 {
            return;
        }
        let addr_space = unsafe { Box::from_raw(addr_space_ptr as *mut UserAddressSpace) };
        unsafe {
            free_userspace_tables(addr_space.pml4_phys());
        }
    }
}

/// Static instance for address space cloning.
pub static KERNEL_AS_CLONER: KernelAddressSpaceCloner = KernelAddressSpaceCloner;

unsafe fn clone_userspace_tables(
    src_pml4_phys: PhysAddr,
    dst_pml4_phys: PhysAddr,
) -> Result<(), AddrSpaceCloneError> {
    let src_pml4 = phys_to_table_ref(src_pml4_phys);
    let dst_pml4 = phys_to_table_mut(dst_pml4_phys);

    for l4_idx in 0..256 {
        let src_entry = src_pml4[l4_idx];
        if !src_entry.is_present() || !src_entry.is_user() {
            continue;
        }

        let dst_pdpt_phys = alloc_zeroed_table()?;
        if let Err(err) = clone_pdpt(src_entry.phys_addr(), dst_pdpt_phys) {
            free_pdpt_tree(dst_pdpt_phys);
            return Err(err);
        }
        dst_pml4[l4_idx] = repoint_table_entry(src_entry, dst_pdpt_phys);
    }

    Ok(())
}

unsafe fn clone_pdpt(
    src_pdpt_phys: PhysAddr,
    dst_pdpt_phys: PhysAddr,
) -> Result<(), AddrSpaceCloneError> {
    let src_pdpt = phys_to_table_mut(src_pdpt_phys);
    let dst_pdpt = phys_to_table_mut(dst_pdpt_phys);

    for l3_idx in 0..512 {
        let src_entry = src_pdpt[l3_idx];
        if !src_entry.is_present() || !src_entry.is_user() {
            continue;
        }
        if src_entry.is_huge() {
            if !src_entry.is_pinned() {
                if let Some(frame) = src_entry.frame() {
                    track_cow_frame(frame)?;
                }
            }
            let shared = shared_leaf_entry(src_entry);
            src_pdpt[l3_idx] = shared;
            dst_pdpt[l3_idx] = shared;
            continue;
        }

        let dst_pd_phys = alloc_zeroed_table()?;
        if let Err(err) = clone_pd(src_entry.phys_addr(), dst_pd_phys) {
            free_pd_tree(dst_pd_phys);
            return Err(err);
        }
        dst_pdpt[l3_idx] = repoint_table_entry(src_entry, dst_pd_phys);
    }

    Ok(())
}

unsafe fn clone_pd(
    src_pd_phys: PhysAddr,
    dst_pd_phys: PhysAddr,
) -> Result<(), AddrSpaceCloneError> {
    let src_pd = phys_to_table_mut(src_pd_phys);
    let dst_pd = phys_to_table_mut(dst_pd_phys);

    for l2_idx in 0..512 {
        let src_entry = src_pd[l2_idx];
        if !src_entry.is_present() || !src_entry.is_user() {
            continue;
        }
        if src_entry.is_huge() {
            if !src_entry.is_pinned() {
                if let Some(frame) = src_entry.frame() {
                    track_cow_frame(frame)?;
                }
            }
            let shared = shared_leaf_entry(src_entry);
            src_pd[l2_idx] = shared;
            dst_pd[l2_idx] = shared;
            continue;
        }

        let dst_pt_phys = alloc_zeroed_table()?;
        if let Err(err) = clone_pt(src_entry.phys_addr(), dst_pt_phys) {
            free_pt_tree(dst_pt_phys);
            return Err(err);
        }
        dst_pd[l2_idx] = repoint_table_entry(src_entry, dst_pt_phys);
    }

    Ok(())
}

unsafe fn clone_pt(
    src_pt_phys: PhysAddr,
    dst_pt_phys: PhysAddr,
) -> Result<(), AddrSpaceCloneError> {
    let src_pt = phys_to_table_mut(src_pt_phys);
    let dst_pt = phys_to_table_mut(dst_pt_phys);
    let mut cleared_writable = [false; 512];

    for l1_idx in 0..512 {
        let src_entry = src_pt[l1_idx];
        if src_entry.is_present() || src_entry.is_prot_none() {
            if !src_entry.is_user() {
                continue;
            }
            let is_pinned = src_entry.is_pinned();
            if !is_pinned {
                if let Some(frame) = src_entry.frame_or_prot_none() {
                    if let Err(err) = track_cow_frame(frame) {
                        for j in 0..l1_idx {
                            let dst_e = dst_pt[j];
                            if (!dst_e.is_present() && !dst_e.is_prot_none())
                                || !dst_e.is_user()
                                || dst_e.is_pinned()
                            {
                                dst_pt[j] = PageTableEntry::from_raw(0);
                                continue;
                            }
                            if let Some(f) = dst_e.frame_or_prot_none() {
                                let rem = COW_TRACKER.dec(f);
                                if rem == 1 && cleared_writable[j] {
                                    let _ = COW_TRACKER.dec(f);
                                }
                            }
                            if cleared_writable[j] {
                                src_pt[j] = PageTableEntry::from_raw(
                                    (src_pt[j].raw() & !PageTableEntry::FLAG_COW)
                                        | PageTableEntry::FLAG_WRITABLE,
                                );
                            }
                            dst_pt[j] = PageTableEntry::from_raw(0);
                        }
                        return Err(err);
                    }
                }
            }
            cleared_writable[l1_idx] =
                !is_pinned && src_entry.is_writable() && !src_entry.is_cow();
            let shared = shared_leaf_entry(src_entry);
            src_pt[l1_idx] = shared;
            dst_pt[l1_idx] = shared;
        }
    }
    Ok(())
}

#[inline]
fn shared_leaf_entry(src_entry: PageTableEntry) -> PageTableEntry {
    // An entry becomes CoW only if it was writable (or already CoW).
    // ELF RO pages must never carry FLAG_COW: the #PF handler treats
    // this flag as authorization to copy and then makes the new page
    // writable. Setting it on code/rodata would bypass the VMA
    // protection after a fork.
    //
    // Each cloned frame remains tracked by COW_TRACKER, including RO pages.
    // `release_leaf_frame` relies on this counter, not FLAG_COW, to know
    // whether the last known reference can be freed.
    if src_entry.is_present()
        && src_entry.is_user()
        && (src_entry.is_writable() || src_entry.is_cow())
        && (src_entry.raw() & PageTableEntry::FLAG_PINNED == 0)
    {
        PageTableEntry::from_raw(
            (src_entry.raw() & !PageTableEntry::FLAG_WRITABLE) | PageTableEntry::FLAG_COW,
        )
    } else {
        src_entry
    }
}

fn alloc_zeroed_table() -> Result<PhysAddr, AddrSpaceCloneError> {
    buddy::alloc_pages(0, crate::memory::AllocFlags::ZEROED)
        .map(|frame| frame.start_address())
        .map_err(|_| AddrSpaceCloneError::OutOfMemory)
}

fn repoint_table_entry(src_entry: PageTableEntry, new_phys: PhysAddr) -> PageTableEntry {
    const ENTRY_FLAG_MASK: u64 = !0x000F_FFFF_FFFF_F000u64;
    PageTableEntry::from_raw(new_phys.as_u64() | (src_entry.raw() & ENTRY_FLAG_MASK))
}

/// Frees the user pages of a dead process at once. The top table stays: it may be the current
/// one, and the parent frees it with the descriptor when it collects the exit status.
///
/// # Safety
/// No thread of the process will run in user mode again, and nobody else reads these tables.
pub unsafe fn release_user_pages(root_pml4_phys: PhysAddr) {
    let flush = || shootdown_sync(TlbFlushType::All, crate::arch::x86_64::smp::percpu::cpu_count());
    let pml4 = phys_to_table_mut(root_pml4_phys);
    // The kernel runs at the bottom of the lower half: its first entry has to stay, and only
    // the user pages next to the kernel go.
    if pml4[0].is_present() && !pml4[0].is_huge() {
        release_user_leaves(pml4[0].phys_addr(), 3);
        flush();
    }
    for l4_idx in 1..256 {
        let entry = pml4[l4_idx];
        if entry.is_present() && !entry.is_huge() && entry.is_user() {
            pml4[l4_idx] = PageTableEntry::from_raw(0);
            flush();
            free_pdpt_tree(entry.phys_addr());
        }
    }
}

/// Frees the user pages below a table, and keeps the tables.
unsafe fn release_user_leaves(table_phys: PhysAddr, level: usize) {
    let table = phys_to_table_mut(table_phys);
    for idx in 0..512 {
        let entry = table[idx];
        if !entry.is_present() && !(level == 1 && entry.is_prot_none()) {
            continue;
        }
        if level > 1 && !entry.is_huge() {
            release_user_leaves(entry.phys_addr(), level - 1);
        } else if entry.is_user() {
            table[idx] = PageTableEntry::from_raw(0);
            if level == 1 {
                release_leaf_frame(entry);
            } else {
                release_huge_frame(entry, 9 * (level - 1));
            }
        }
    }
}

/// Number of pages, tables included, that `release_user_pages` would free: those that no other
/// process shares.
///
/// # Safety
/// The tables must stay as they are during the call.
pub unsafe fn count_own_pages(root_pml4_phys: PhysAddr) -> u64 {
    unsafe fn count(table_phys: PhysAddr, level: u32) -> u64 {
        let table = phys_to_table_ref(table_phys);
        let mut pages = 1;
        for idx in 0..512 {
            let entry = table[idx];
            if !entry.is_present() && !(level == 1 && entry.is_prot_none()) {
                continue;
            }
            if level > 1 && !entry.is_huge() {
                pages += count(entry.phys_addr(), level - 1);
            } else if entry.is_user() && !entry.is_pinned() {
                let own = entry.frame_or_prot_none().is_some_and(|f| COW_TRACKER.ref_count(f) <= 1);
                pages += u64::from(own) << (9 * (level - 1));
            }
        }
        pages
    }
    let pml4 = phys_to_table_ref(root_pml4_phys);
    (0..256).map(|i| pml4[i]).filter(|e| e.is_present() && !e.is_huge()).map(|e| count(e.phys_addr(), 3)).sum()
}

unsafe fn free_userspace_tables(root_pml4_phys: PhysAddr) {
    let pml4 = phys_to_table_ref(root_pml4_phys);
    for l4_idx in 0..256 {
        let entry = pml4[l4_idx];
        if entry.is_present() && !entry.is_huge() {
            free_pdpt_tree(entry.phys_addr());
        }
    }
    let _ = buddy::free_pages(Frame::containing(root_pml4_phys), 0);
}

unsafe fn free_pdpt_tree(pdpt_phys: PhysAddr) {
    let pdpt = phys_to_table_ref(pdpt_phys);
    for l3_idx in 0..512 {
        let entry = pdpt[l3_idx];
        if !entry.is_present() {
            continue;
        }
        if entry.is_huge() {
            if entry.is_user() {
                release_huge_frame(entry, 18);
            }
        } else {
            free_pd_tree(entry.phys_addr());
        }
    }
    let _ = buddy::free_pages(Frame::containing(pdpt_phys), 0);
}

unsafe fn free_pd_tree(pd_phys: PhysAddr) {
    let pd = phys_to_table_ref(pd_phys);
    for l2_idx in 0..512 {
        let entry = pd[l2_idx];
        if !entry.is_present() {
            continue;
        }
        if entry.is_huge() {
            if entry.is_user() {
                release_huge_frame(entry, 9);
            }
        } else {
            free_pt_tree(entry.phys_addr());
        }
    }
    let _ = buddy::free_pages(Frame::containing(pd_phys), 0);
}

unsafe fn free_pt_tree(pt_phys: PhysAddr) {
    let pt = phys_to_table_ref(pt_phys);
    for l1_idx in 0..512 {
        let entry = pt[l1_idx];
        if !entry.is_present() && !entry.is_prot_none() {
            continue;
        }
        if !entry.is_user() {
            continue;
        }
        release_leaf_frame(entry);
    }
    let _ = buddy::free_pages(Frame::containing(pt_phys), 0);
}

fn release_leaf_frame(entry: PageTableEntry) {
    if entry.is_pinned() {
        return;
    }
    let Some(frame) = entry.frame_or_prot_none() else {
        return;
    };
    let remaining = COW_TRACKER.dec(frame);
    // `remaining == 0` is the last explicitly tracked reference: the
    // frame must be freed. `u32::MAX` means "untracked" and is only
    // freeable for a non-CoW entry; an untracked CoW entry is
    // deliberately preserved, because its sharing cannot be proven.
    let will_free = remaining == 0 || (remaining == u32::MAX && !entry.is_cow());
    if will_free {
        let _ = buddy::free_pages(frame, 0);
    }
}

/// A teardown must never reduce to zero the count of a leaf
/// still marked CoW.
#[inline]
#[allow(dead_code)]
fn cow_teardown_underflow(entry: PageTableEntry, remaining: u32) -> bool {
    remaining == 0 && entry.is_cow()
}

fn release_huge_frame(entry: PageTableEntry, order: usize) {
    if entry.is_pinned() {
        return;
    }
    let Some(frame) = entry.frame() else {
        return;
    };
    let remaining = COW_TRACKER.dec(frame);
    let will_free = remaining == 0 || (remaining == u32::MAX && !entry.is_cow());
    if will_free {
        let _ = buddy::free_pages(frame, order);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_entry_turns_writable_page_into_cow() {
        let frame = Frame::containing(PhysAddr::new(0x20_000));
        let entry = PageTableEntry::new(
            frame,
            PageTableEntry::FLAG_PRESENT
                | PageTableEntry::FLAG_WRITABLE
                | PageTableEntry::FLAG_USER,
        );

        let shared = shared_leaf_entry(entry);

        assert!(shared.is_present());
        assert!(shared.is_user());
        assert!(shared.is_cow());
        assert!(!shared.is_writable());
        assert_eq!(shared.phys_addr().as_u64(), entry.phys_addr().as_u64());
    }

    #[test]
    fn cow_teardown_underflow_reports_only_zero_count_cow_entries() {
        let frame = Frame::containing(PhysAddr::new(0x22_000));
        let cow = PageTableEntry::new(
            frame,
            PageTableEntry::FLAG_PRESENT | PageTableEntry::FLAG_USER | PageTableEntry::FLAG_COW,
        );
        let plain = PageTableEntry::new(
            frame,
            PageTableEntry::FLAG_PRESENT | PageTableEntry::FLAG_USER,
        );

        assert!(cow_teardown_underflow(cow, 0));
        assert!(!cow_teardown_underflow(cow, 1));
        assert!(!cow_teardown_underflow(plain, 0));
    }

    #[test]
    fn shared_entry_preserves_read_only_mapping_without_cow_flag() {
        // An RO page stays RO: FLAG_COW would mistakenly authorize a write
        // via the CoW fault handler after the fork.
        let frame = Frame::containing(PhysAddr::new(0x24_000));
        let entry = PageTableEntry::new(
            frame,
            PageTableEntry::FLAG_PRESENT | PageTableEntry::FLAG_USER,
        );

        let shared = shared_leaf_entry(entry);

        assert!(shared.is_present());
        assert!(shared.is_user());
        assert!(!shared.is_cow());
        assert!(!shared.is_writable());
        assert_eq!(shared.phys_addr().as_u64(), entry.phys_addr().as_u64());
    }

    #[test]
    fn shared_entry_preserves_existing_cow_mapping() {
        let frame = Frame::containing(PhysAddr::new(0x28_000));
        let entry = PageTableEntry::new(
            frame,
            PageTableEntry::FLAG_PRESENT | PageTableEntry::FLAG_USER | PageTableEntry::FLAG_COW,
        );

        let shared = shared_leaf_entry(entry);

        assert!(shared.is_present());
        assert!(shared.is_user());
        assert!(shared.is_cow());
        assert!(!shared.is_writable());
        assert_eq!(shared.phys_addr().as_u64(), entry.phys_addr().as_u64());
    }
}
