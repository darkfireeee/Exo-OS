//! The memory of a kernel that leaves.
//!
//! What it writes for the next one (`exophoenix/heritage`) needs lists and strings, and what gives memory may be what is damaged. From
//! then on, all of it comes from one block that nothing has used, by simply going forwards; nothing is given back, as nobody will use
//! it again. When that block is over, the usual ways are tried.

use core::alloc::Layout;
use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

const SIZE: usize = 1 << 20;

#[repr(C, align(4096))]
struct Block(UnsafeCell<[u8; SIZE]>);

// SAFETY: each byte is given once, by an atomic addition.
unsafe impl Sync for Block {}

static BLOCK: Block = Block(UnsafeCell::new([0; SIZE]));
static USED: AtomicUsize = AtomicUsize::new(0);
static IS_LAST: AtomicBool = AtomicBool::new(false);

/// This kernel only has to say what it knows, and stops.
pub fn begin() {
    IS_LAST.store(true, Ordering::Release);
}

#[inline(always)]
pub fn is_last() -> bool {
    IS_LAST.load(Ordering::Relaxed)
}

/// Bytes that nobody has used: all zero. `None` if there is not enough left.
#[cold]
pub fn take(layout: Layout) -> Option<*mut u8> {
    let at = take_from(&USED, layout, SIZE)?;
    // SAFETY: inside of the block.
    Some(unsafe { BLOCK.0.get().cast::<u8>().add(at) })
}

/// Where `layout` goes in a block of `size` bytes, that is aligned to a page and has its first `used` ones taken.
fn take_from(used: &AtomicUsize, layout: Layout, size: usize) -> Option<usize> {
    let place = |used: usize| Some(used.checked_next_multiple_of(layout.align())?);
    let end = |used: usize| place(used)?.checked_add(layout.size()).filter(|&end| end <= size);
    if layout.align() > 4096 {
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
        assert_eq!(take_from(&AtomicUsize::new(usize::MAX - 2), Layout::from_size_align(16, 8).unwrap(), 8192), None);
    }
}
