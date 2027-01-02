//! The memory of a kernel that leaves.
//!
//! What it writes for the next one (`exophoenix/heritage`) needs lists and strings, and what gives memory may be what is damaged. From
//! then on, all of it comes from one block that nothing has used, by simply going forwards; nothing is given back, as nobody will use
//! it again. When that block is over, the usual ways are tried.
//!
//! The next kernel erases that block. Whole pages may be for it, as those of the files are: they come from pages kept aside, that it
//! finds where they are.

use core::alloc::Layout;
use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

use crate::memory::core::{phys_to_virt, AllocFlags, PhysAddr, PAGE_SIZE};
use crate::memory::physical::allocator::buddy::alloc_page;

const SIZE: usize = 1 << 20;

#[repr(C, align(4096))]
struct Block(UnsafeCell<[u8; SIZE]>);

// SAFETY: each byte is given once, by an atomic addition.
unsafe impl Sync for Block {}

static BLOCK: Block = Block(UnsafeCell::new([0; SIZE]));
static USED: AtomicUsize = AtomicUsize::new(0);
static IS_LAST: AtomicBool = AtomicBool::new(false);

/// Physical addresses of pages kept aside, 0 for none.
static PAGES: [AtomicU64; 96] = [const { AtomicU64::new(0) }; 96];

/// Called once, when all is well.
pub fn keep_pages_aside() {
    for place in &PAGES {
        if let Ok(frame) = alloc_page(AllocFlags::NONE) {
            place.store(frame.phys_addr().as_u64(), Ordering::Release);
        }
    }
}

/// A page, by its physical address: one of those kept aside if this kernel leaves. `None` if there is no memory.
pub fn take_page() -> Option<u64> {
    let kept = || PAGES.iter().map(|place| place.swap(0, Ordering::AcqRel)).find(|&page| page != 0);
    is_last().then(kept).flatten().or_else(|| alloc_page(AllocFlags::NONE).ok().map(|frame| frame.phys_addr().as_u64()))
}

/// This kernel only has to say what it knows, and stops.
pub fn begin() {
    IS_LAST.store(true, Ordering::Release);
}

#[inline(always)]
pub fn is_last() -> bool {
    IS_LAST.load(Ordering::Relaxed)
}

/// Bytes that nobody has: all zero if `is_zeroed`. `None` if there is not enough left.
#[cold]
pub fn take(layout: Layout, is_zeroed: bool) -> Option<*mut u8> {
    if layout.size() == PAGE_SIZE && layout.align() == PAGE_SIZE {
        let page = phys_to_virt(PhysAddr::new(take_page()?)).as_u64() as *mut u8;
        if is_zeroed {
            // SAFETY: a page that nobody else has.
            unsafe { page.write_bytes(0, PAGE_SIZE) };
        }
        return Some(page);
    }
    let at = take_from(&USED, layout, SIZE)?;
    // SAFETY: inside of the block.
    Some(unsafe { BLOCK.0.get().cast::<u8>().add(at) })
}

/// Where `layout` goes in a block of `size` bytes, that is aligned to a page and has its first `used` ones taken.
fn take_from(used: &AtomicUsize, layout: Layout, size: usize) -> Option<usize> {
    let place = |used: usize| Some(used.checked_next_multiple_of(layout.align())?);
    let end = |used: usize| place(used)?.checked_add(layout.size()).filter(|&end| end <= size);
    // Pages are somebody else's.
    if layout.align() >= PAGE_SIZE {
        return None;
    }
    used.fetch_update(Ordering::AcqRel, Ordering::Acquire, end).ok().and_then(place)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_byte_is_given_once_until_there_are_none() {
        let used = AtomicUsize::new(0);
        let mut last_end = 0;
        for i in 0..200 {
            let layout = Layout::from_size_align(1 + i * 7 % 90, 1 << (i % 8)).unwrap();
            let at = take_from(&used, layout, 1 << 20).unwrap();
            assert!(at >= last_end && at % layout.align() == 0);
            last_end = at + layout.size();
        }
        let left = Layout::from_size_align(8192 - 100, 1).unwrap();
        let used = AtomicUsize::new(100);
        assert_eq!(take_from(&used, Layout::from_size_align(8192 - 99, 1).unwrap(), 8192), None);
        assert_eq!(take_from(&used, left, 8192), Some(100));
        assert_eq!(take_from(&used, Layout::from_size_align(1, 1).unwrap(), 8192), None);
        // What the next kernel may look for is never in a block that it erases.
        assert_eq!(take_from(&AtomicUsize::new(0), Layout::from_size_align(4096, 4096).unwrap(), 1 << 20), None);
        assert_eq!(take_from(&AtomicUsize::new(usize::MAX - 2), Layout::from_size_align(16, 8).unwrap(), 8192), None);
    }
}
