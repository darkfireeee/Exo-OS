//! The page tables of the programs that are kept: x86-64 says what they are, and not the kernel that has made them.

use super::place;
use crate::memory::cow::tracker::COW_TRACKER;
use crate::memory::core::{Frame, PhysAddr};
use crate::memory::virt::address_space::KERNEL_AS;
use crate::memory::virt::page_table::PageTableEntry;

const PAGE: u64 = 4096;
/// The entries of the top table that are those of the program.
const OWN: usize = 256;

fn entry(table: u64, at: usize) -> PageTableEntry {
    // SAFETY: a page of a table, that nobody changes: checked by `each_page_of`, or kept since.
    PageTableEntry::from_raw(unsafe { place::at(table).cast::<u64>().add(at).read_volatile() })
}

/// Gives each page of a program to `see`, tables included, each table before what it leads to. With the entry of those that the
/// program has, and none for a table. `false` as soon as `see` says so, or if a page is of a kind that is never kept.
pub(super) fn each_page_of(root: u64, see: &mut dyn FnMut(u64, Option<PageTableEntry>) -> bool) -> bool {
    fn walk(table: u64, level: u32, entries: usize, see: &mut dyn FnMut(u64, Option<PageTableEntry>) -> bool) -> bool {
        // The table is looked at once `see` has said that there is memory there.
        if !see(table, None) {
            return false;
        }
        (0..entries).all(|at| {
            let entry = entry(table, at);
            if level > 1 {
                return !entry.is_present() || !entry.is_huge() && walk(entry.phys_addr().as_u64(), level - 1, 512, see);
            }
            // What belongs to somebody else than the program was refused by the kernel before.
            entry.frame_or_prot_none().is_none_or(|frame| !entry.is_pinned() && see(frame.phys_addr().as_u64(), Some(entry)))
        })
    }
    walk(root, 4, OWN, see)
}

/// Keeps the pages of this program. One that several programs have since a `fork` is counted once more for each of them.
///
/// `false` if a page has two uses that do not go together. Tables have no seal: damaged ones would let a program write in the
/// memory of another one, or in its own tables. Each table is only gone through once: they may lead back to themselves.
pub(super) fn keep(root: u64, may_be: &dyn Fn(u64) -> bool) -> bool {
    each_page_of(root, &mut |page, entry| {
        let may_be_shared = entry.is_some_and(|entry| !entry.is_writable());
        if !may_be(page) {
            return false;
        }
        if !place::is_kept(page) {
            place::keep(page);
            if may_be_shared {
                place::keep_to_share(page);
            }
            return true;
        }
        let is_shared = may_be_shared && place::is_kept_to_share(page);
        if is_shared {
            COW_TRACKER.inc(Frame::containing(PhysAddr::new(page)));
        }
        is_shared
    })
}

/// A top table for this kernel, that leads to the memory of a program that has `root` for its former one.
///
/// # Safety
/// The pages of `root` are kept, and nobody else has them.
pub(super) unsafe fn new_top(root: u64) -> Option<u64> {
    let top = place::take()?;
    // They are those of somebody from now on: as any page that this kernel has given.
    let _is_whole = each_page_of(root, &mut |page, _| {
        place::is_somebodys(page);
        true
    });
    // SAFETY: a new page, and the former table, that nobody uses any more.
    unsafe {
        let (new, old) = (place::at(top).cast::<u64>(), place::at(root).cast::<u64>());
        new.write_bytes(0, 512);
        new.copy_from_nonoverlapping(old, OWN);
        KERNEL_AS.sync_kernel_half_into(PhysAddr::new(top));
    }
    place::give_back(root);
    Some(top)
}

const _: () = assert!(PAGE == crate::memory::core::PAGE_SIZE as u64);
