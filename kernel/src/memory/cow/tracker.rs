// kernel/src/memory/cow/tracker.rs
//
// How many programs share each page since a `fork`. The count is in the entry of the page in
// `FRAME_DESCRIPTORS`: there is one for every page, so sharing never fails and never slows down.
// LAYER 0 — no external dependencies.

use crate::memory::core::types::Frame;
use crate::memory::physical::frame::descriptor::FRAME_DESCRIPTORS;
use core::sync::atomic::Ordering;

pub struct CowTracker(());

/// The answer of [`CowTracker::dec`] for a page that was never shared.
const NOT_SHARED: u32 = u32::MAX;

impl CowTracker {
    /// One more program uses this page: 2 the first time. The registers of a device are not counted, since
    /// nobody frees them.
    pub fn inc(&self, frame: Frame) -> u32 {
        const FIRST: u32 = 2;
        let Some(entry) = FRAME_DESCRIPTORS.find(frame) else { return FIRST };
        let more = |count: u32| Some(if count == 0 { FIRST } else { count + 1 });
        // `more` always has an answer.
        entry.sharers.fetch_update(Ordering::AcqRel, Ordering::Acquire, more).ok().and_then(more).unwrap_or(FIRST)
    }

    /// One program less. Returns how many are left: with 0, the caller frees the page. `u32::MAX` if it was
    /// never shared: this says nothing of who uses it.
    pub fn dec(&self, frame: Frame) -> u32 {
        let Some(entry) = FRAME_DESCRIPTORS.find(frame) else { return NOT_SHARED };
        let less = |count: u32| count.checked_sub(1);
        entry.sharers.fetch_update(Ordering::AcqRel, Ordering::Acquire, less).map_or(NOT_SHARED, |count| count - 1)
    }

    /// Nobody shares anything: only before any program has started.
    #[cfg(not(test))]
    pub fn forget_all(&self) {
        FRAME_DESCRIPTORS.each(&mut |entry| entry.sharers.store(0, Ordering::Release));
    }

    /// Programs that use the page.
    pub fn ref_count(&self, frame: Frame) -> u32 {
        self.tracked_ref_count(frame).unwrap_or(1)
    }

    /// The same, None if it was never shared.
    pub fn tracked_ref_count(&self, frame: Frame) -> Option<u32> {
        FRAME_DESCRIPTORS.find(frame).map(|entry| entry.sharers.load(Ordering::Acquire)).filter(|&count| count != 0)
    }

    #[cfg(test)]
    #[inline]
    pub fn is_shared(&self, frame: Frame) -> bool {
        self.ref_count(frame) >= 2
    }
}

pub static COW_TRACKER: CowTracker = CowTracker(());

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::core::PhysAddr;

    /// Pages that no other test uses.
    fn page(number: u64) -> Frame {
        Frame::containing(PhysAddr::new(0x1_4000_0000 + number * 4096))
    }

    #[test]
    fn dec_on_untracked_frame_returns_sentinel() {
        assert_eq!(COW_TRACKER.dec(page(0)), u32::MAX);
        assert_eq!(COW_TRACKER.tracked_ref_count(page(0)), None);
    }

    #[test]
    fn ref_count_reads_consistent_tracked_value() {
        let frame = page(1);
        assert_eq!(COW_TRACKER.ref_count(frame), 1);
        assert_eq!(COW_TRACKER.inc(frame), 2);
        assert_eq!(COW_TRACKER.inc(frame), 3);
        assert_eq!(COW_TRACKER.tracked_ref_count(frame), Some(3));
        assert_eq!((COW_TRACKER.dec(frame), COW_TRACKER.dec(frame)), (2, 1));
        assert!(!COW_TRACKER.is_shared(frame));
        assert_eq!(COW_TRACKER.dec(frame), 0, "the last one frees the page");
        assert_eq!(COW_TRACKER.dec(frame), u32::MAX);
    }

    /// A program of 1 GiB that forks. The former table was full after 65,536 pages, and `fork` failed.
    #[test]
    fn a_large_program_can_be_shared() {
        const PAGES: u64 = 262_144;
        for number in 0..PAGES {
            assert_eq!(COW_TRACKER.inc(page(1000 + number)), 2);
        }
        for number in 0..PAGES {
            assert_eq!(COW_TRACKER.dec(page(1000 + number)), 1);
            assert_eq!(COW_TRACKER.dec(page(1000 + number)), 0);
        }
    }

    #[test]
    fn registers_of_a_device_are_never_freed() {
        let registers = Frame::containing(PhysAddr::new(0x38_0000_0000));
        assert_eq!(COW_TRACKER.inc(registers), 2);
        assert_eq!(COW_TRACKER.tracked_ref_count(registers), None);
        assert_eq!(COW_TRACKER.dec(registers), u32::MAX);
    }
}
