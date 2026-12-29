//! # arch/x86_64/together.rs — The memory of a program, for a processor that shares the kernel with others
//!
//! See `smp/kernel_lock.rs`. What the functions of this file touch:
//!
//! - The tables and the areas of the program that runs here. Its other threads that come here at the same time wait
//!   for each other (`lock_pt`), and only add pages. Everything else that changes them is alone in the kernel, or is
//!   the only thread of the program that runs ([`tlb::runs_only_here`]).
//! - The allocators of pages and of the kernel, that have their own locks.
//! - The count of those that share a page since a `fork`, which is atomic: each one leaves the page once it has
//!   copied it, and the last one frees it.
//!
//! They never sleep. Whenever something is out of the ordinary, they say so and nothing has changed: the caller starts
//! again alone.

use super::memory_iface::UserFaultAllocator;
use super::smp::percpu::read_current_tcb;
use crate::memory::core::{phys_to_virt, PhysAddr, VirtAddr, PAGE_SIZE};
use crate::memory::virt::address_space::tlb;
use crate::memory::virt::fault::handler::{give_first_page, handle_page_fault, FaultAllocator};
use crate::memory::virt::fault::{FaultCause, FaultContext};
use crate::memory::virt::page_table::{PageTableEntry, PageTableWalker, WalkResult};
use crate::memory::virt::vma::VmaBacking;
use crate::memory::virt::UserAddressSpace;
use crate::process::core::pcb::ProcessControlBlock;
use crate::process::core::{pid::Pid, registry::PROCESS_REGISTRY};
use crate::scheduler::core::task::ThreadControlBlock;
use crate::syscall::validation::USER_ADDR_MAX;

/// The thread that runs here.
pub fn thread() -> Option<&'static ThreadControlBlock> {
    // SAFETY: Ring 0. The current thread is alive as long as it runs.
    unsafe { (read_current_tcb() as *const ThreadControlBlock).as_ref() }
}

/// Its program.
pub fn program() -> Option<&'static ProcessControlBlock> {
    PROCESS_REGISTRY.find_by_pid(Pid(thread()?.pid.0))
}

/// The memory of the program that runs here.
pub fn memory() -> Option<&'static UserAddressSpace> {
    let space = program()?.address_space_ptr() as *const UserAddressSpace;
    // SAFETY: it lives as long as the threads of the program.
    unsafe { space.as_ref() }
}

/// True if the current program may change its own memory here: none of its other threads runs, and nobody has fallen
/// asleep in the middle of a change.
pub fn may_change(space: &UserAddressSpace) -> bool {
    tlb::runs_only_here(space.pml4_phys()) && space.lock_pt_briefly().is_some()
}

/// Gives the current program the page of `address`, that it needs now. `false`: somebody has to look at it alone.
///
/// Only for a new page, full of zeros or of what the file of the program has there, and for the copy of a page shared since
/// a `fork`.
pub fn give_page(space: &UserAddressSpace, address: u64, is_write: bool) -> bool {
    let page = VirtAddr::new(address & !(PAGE_SIZE as u64 - 1));
    let root = space.pml4_phys();
    let Some(_tables) = space.lock_pt_briefly() else { return false };
    let Some(area) = space.find_vma(page) else { return false };
    let pages = UserFaultAllocator::new(space, true);
    let entry = PageTableEntry::from_raw(pages.read_pte_raw(page));
    // SAFETY: areas only go away while the program has a single thread that runs, or alone.
    let backing = unsafe { (*area).backing };
    // The file of a program is in memory as long as the program runs, and never changes.
    let is_new = entry.raw() == 0 && matches!(backing, VmaBacking::Anonymous | VmaBacking::File);
    let is_copy = entry.is_present() && entry.is_cow() && is_write && tlb::runs_only_here(root);
    // Given meanwhile to another thread. There is nothing to do, not even for the other processors: this one forgets a
    // translation that has just failed.
    let is_there = entry.is_present() && entry.is_user() && !entry.is_cow() && (!is_write || entry.is_writable());
    if is_there {
        super::exceptions::page_fault::sync_kpti_user_fault_mapping(address, root.as_u64());
        return true;
    }
    if !is_new && !is_copy {
        return false;
    }
    let cause = if is_write { FaultCause::Write } else { FaultCause::Read };
    let context = FaultContext::new(page, cause, false).with_present(entry.is_present()).with_vma(area);
    let result = if is_new {
        // SAFETY: as above.
        give_first_page(&context, unsafe { &*area }, &pages)
    } else {
        handle_page_fault(&context, &pages)
    };
    if !result.is_handled() {
        return false;
    }
    super::exceptions::page_fault::sync_kpti_user_fault_mapping(address, root.as_u64());
    true
}

/// The byte at `address` in memory, if the program may read it, or write it.
pub fn page_of(space: &UserAddressSpace, address: u64, is_write: bool) -> Option<PhysAddr> {
    let find = || match PageTableWalker::new(space.pml4_phys()).walk_read(VirtAddr::new(address)) {
        WalkResult::Leaf { entry, .. } if entry.is_user() && (!is_write || entry.is_writable() && !entry.is_cow()) => {
            Some(PhysAddr::new(entry.phys_addr().as_u64() + address % PAGE_SIZE as u64))
        }
        _ => None,
    };
    find().or_else(|| if give_page(space, address, is_write) { find() } else { None })
}

/// Calls `on_piece` for each part of `[address, address + len)`: where the kernel sees it, where it is in the whole,
/// and its length. `false` if the program has no such memory, or if somebody has to look at it alone.
fn pieces(space: &UserAddressSpace, address: u64, len: usize, is_write: bool, mut on_piece: impl FnMut(u64, usize, usize)) -> bool {
    if len != 0 && (address == 0 || address.checked_add(len as u64).is_none_or(|end| end > USER_ADDR_MAX)) {
        return false;
    }
    let mut done = 0;
    while done < len {
        let here = address + done as u64;
        let size = (len - done).min(PAGE_SIZE - here as usize % PAGE_SIZE);
        let Some(place) = page_of(space, here, is_write) else { return false };
        on_piece(phys_to_virt(place).as_u64(), done, size);
        done += size;
    }
    true
}

/// True if the current program may read, or write, all of `[address, address + len)`. It stays so as long as the kernel
/// is shared.
pub fn has(space: &UserAddressSpace, address: u64, len: usize, is_write: bool) -> bool {
    pieces(space, address, len, is_write, |_, _, _| {})
}

/// Stores `bytes` in the memory of the current program. `false`: perhaps only some of them were.
pub fn store(space: &UserAddressSpace, to: u64, bytes: &[u8]) -> bool {
    pieces(space, to, bytes.len(), true, |seen, at, size| {
        // SAFETY: a page of the program, that stays there as long as the kernel is shared; `at + size` is in `bytes`.
        unsafe { core::ptr::copy_nonoverlapping(bytes.as_ptr().add(at), seen as *mut u8, size) };
    })
}
