//! The pages that a letter is written on, and those that it names.

#[cfg(not(test))]
pub use machine::*;
#[cfg(test)]
pub use simulated::*;

/// Words of a page.
pub const WORDS: usize = 512;
pub type Sheet = [u64; WORDS];

/// Of whole words, one after the other. Not against an attacker, that would have all of the kernel already: against what damages
/// memory.
pub fn sum(start: u64, words: impl Iterator<Item = u64>) -> u64 {
    words.fold(start ^ 0x9E37_79B9_7F4A_7C15, |sum, word| (sum ^ word).rotate_left(23).wrapping_mul(0xD6E8_FEB8_6659_FD93))
}

/// The seal of a page as a whole.
///
/// # Safety
/// There is memory at `page`, that nobody changes meanwhile.
pub unsafe fn seal_of(page: u64) -> u64 {
    let words = at(page).cast::<u64>();
    // SAFETY: caller's contract.
    sum(0, (0..WORDS).map(|i| unsafe { words.add(i).read_volatile() }))
}

#[cfg(not(test))]
mod machine {
    use super::Sheet;
    use core::sync::atomic::{AtomicU64, Ordering};
    use crate::memory::core::{phys_to_virt, AllocFlags, Frame, PhysAddr, VirtAddr};
    use crate::memory::physical::allocator::buddy::{alloc_page, free_page};
    use crate::memory::physical::frame::descriptor::{FrameFlags, FRAME_DESCRIPTORS};

    /// Pages for a kernel that leaves: what gives memory may be what is damaged.
    static RESERVE: [AtomicU64; 96] = [const { AtomicU64::new(0) }; 96];

    /// Called once, when all is well.
    pub fn fill_the_reserve() {
        for place in &RESERVE {
            if let Ok(frame) = alloc_page(AllocFlags::NONE) {
                place.store(frame.phys_addr().as_u64(), Ordering::Release);
            }
        }
    }

    /// A new page. `None` if there is no memory.
    pub fn take() -> Option<u64> {
        let kept = || RESERVE.iter().map(|place| place.swap(0, Ordering::AcqRel)).find(|&page| page != 0);
        let is_leaving = crate::exophoenix::heritage::is_at_work();
        is_leaving.then(kept).flatten().or_else(|| alloc_page(AllocFlags::NONE).ok().map(|frame| frame.phys_addr().as_u64()))
    }

    /// Where the kernel sees this page.
    pub fn at(page: u64) -> *mut Sheet {
        phys_to_virt(PhysAddr::new(page)).as_u64() as *mut Sheet
    }

    /// The page that the kernel sees there.
    pub fn address_of(place: *const u8) -> u64 {
        crate::memory::core::address::virt_to_phys_physmap(VirtAddr::new(place as u64)).as_u64()
    }

    fn descriptor(page: u64) -> Option<&'static crate::memory::physical::frame::descriptor::FrameDescEntry> {
        FRAME_DESCRIPTORS.find(Frame::from_phys_addr(PhysAddr::new(page)))
    }

    /// Kept out of the way for the letter.
    pub fn is_kept(page: u64) -> bool {
        descriptor(page).is_some_and(|page| page.flags().contains(FrameFlags::KEPT))
    }

    pub fn keep(page: u64) {
        if let Some(page) = descriptor(page) {
            page.set_flag(FrameFlags::KEPT);
        }
    }

    pub fn is_kept_to_share(page: u64) -> bool {
        descriptor(page).is_some_and(|page| page.flags().contains(FrameFlags::KEPT_TO_SHARE))
    }

    pub fn keep_to_share(page: u64) {
        if let Some(page) = descriptor(page) {
            page.set_flag(FrameFlags::KEPT_TO_SHARE);
        }
    }

    /// No page is kept any more, nor shared. Nobody has any yet.
    pub fn forget_all() {
        FRAME_DESCRIPTORS.each(&mut |page| {
            page.clear_flag(FrameFlags::KEPT);
            page.clear_flag(FrameFlags::KEPT_TO_SHARE);
        });
        crate::memory::cow::tracker::COW_TRACKER.forget_all();
    }

    /// From now on, this page is as one that somebody has asked for. `false` if it was so already.
    pub fn is_somebodys(page: u64) -> bool {
        let was_kept = is_kept(page);
        if let Some(page) = descriptor(page) {
            page.clear_flag(FrameFlags::KEPT);
            page.clear_flag(FrameFlags::KEPT_TO_SHARE);
        }
        was_kept
    }

    pub fn give_back(page: u64) {
        // Refused for one that is free already: there is nothing to give back.
        let _is_back = free_page(Frame::from_phys_addr(PhysAddr::new(page))).is_ok();
    }
}

/// Addresses are those of the test itself.
#[cfg(test)]
mod simulated {
    use super::{Sheet, WORDS};
    use alloc::boxed::Box;
    extern crate std;
    use std::collections::BTreeSet;
    use std::cell::RefCell;

    #[repr(C, align(4096))]
    struct Aligned(Sheet);

    std::thread_local! {
        /// Each test has its own machine.
        static KEPT: RefCell<BTreeSet<u64>> = const { RefCell::new(BTreeSet::new()) };
        static TO_SHARE: RefCell<BTreeSet<u64>> = const { RefCell::new(BTreeSet::new()) };
    }

    pub fn take() -> Option<u64> {
        // Full of what somebody else has left.
        Some(Box::into_raw(Box::new(Aligned([0xABAB_ABAB_ABAB_ABAB; WORDS]))) as u64)
    }

    pub fn at(page: u64) -> *mut Sheet {
        page as *mut Sheet
    }

    pub fn address_of(place: *const u8) -> u64 {
        place as u64
    }

    pub fn is_kept(page: u64) -> bool {
        KEPT.with_borrow(|kept| kept.contains(&page))
    }

    pub fn keep(page: u64) {
        KEPT.with_borrow_mut(|kept| kept.insert(page));
    }

    pub fn is_kept_to_share(page: u64) -> bool {
        TO_SHARE.with_borrow(|kept| kept.contains(&page))
    }

    pub fn keep_to_share(page: u64) {
        TO_SHARE.with_borrow_mut(|kept| kept.insert(page));
    }

    pub fn forget_all() {
        KEPT.take();
        TO_SHARE.take();
    }

    pub fn is_somebodys(page: u64) -> bool {
        TO_SHARE.with_borrow_mut(|kept| kept.remove(&page));
        KEPT.with_borrow_mut(|kept| kept.remove(&page))
    }

    pub fn give_back(page: u64) {
        // SAFETY: one of `take`, or a page of a file, that has the same layout: nobody uses it any more.
        drop(unsafe { Box::from_raw(page as *mut Aligned) });
    }
}
