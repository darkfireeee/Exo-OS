// kernel/src/memory/physical/frame/pool.rs
//
// A few free pages in the hands of each CPU.
// Layer 0 — no external dependencies.
//
// The buddy allocator has one lock, and joins each page that comes back with its neighbours, to cut the block again
// for the next one. A program that gets and gives back a few pages does this for nothing, and the others wait.
//
// A page here belongs to the buddy allocator as if it were in use: never given twice, never joined. Its descriptor
// says that it is free, so that nobody can give it back once more.

use crate::arch::x86_64::smp::{kernel_lock, percpu};
use crate::memory::core::{Frame, PhysAddr, MAX_CPUS, PER_CPU_POOL_BATCH, PER_CPU_POOL_SIZE};
use crate::memory::physical::frame::descriptor::{FrameFlags, FRAME_DESCRIPTORS};
use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

/// The last page that has come back is the first to leave: it is still in the cache of the CPU.
#[repr(align(64))]
pub struct FramePool {
    /// Only read by the others.
    count: AtomicUsize,
    /// Numbers of pages.
    frames: UnsafeCell<[u64; PER_CPU_POOL_SIZE]>,
}

// SAFETY: `frames` is only used by the CPU that the pool belongs to, with its interrupts off, or by one that is alone
// in the kernel: see `with_own` and `empty_all`.
unsafe impl Sync for FramePool {}

impl FramePool {
    const fn new() -> Self {
        Self { count: AtomicUsize::new(0), frames: UnsafeCell::new([0; PER_CPU_POOL_SIZE]) }
    }

    /// # Safety
    /// Nobody else uses this pool.
    unsafe fn pop(&self) -> Option<Frame> {
        let count = self.count.load(Ordering::Relaxed).checked_sub(1)?;
        // SAFETY: contract of this function; `count` is below the size.
        let number = unsafe { (*self.frames.get())[count] };
        self.count.store(count, Ordering::Relaxed);
        let frame = Frame::containing(PhysAddr::new(number << 12));
        FRAME_DESCRIPTORS.get(frame).clear_flag(FrameFlags::FREE);
        Some(frame)
    }

    /// `false` if there is no room.
    ///
    /// # Safety
    /// Nobody else uses this pool, and nobody uses this page any more.
    unsafe fn push(&self, frame: Frame) -> bool {
        let count = self.count.load(Ordering::Relaxed);
        if count == PER_CPU_POOL_SIZE {
            return false;
        }
        FRAME_DESCRIPTORS.get(frame).swap_flags(FrameFlags::FREE);
        // SAFETY: contract of this function; `count` is below the size.
        unsafe { (*self.frames.get())[count] = frame.pfn() };
        self.count.store(count + 1, Ordering::Relaxed);
        true
    }

    /// Takes a page. If there is none, `more` gives the first of [`PER_CPU_POOL_BATCH`] pages in a row.
    ///
    /// # Safety
    /// Nobody else uses this pool.
    unsafe fn take(&self, more: impl FnOnce() -> Option<Frame>) -> Option<Frame> {
        // SAFETY: contract of this function. Nobody has the new pages yet.
        unsafe {
            if self.count.load(Ordering::Relaxed) == 0 {
                let first = more()?;
                // The first one leaves first.
                for i in (0..PER_CPU_POOL_BATCH as u64).rev() {
                    self.push(Frame::containing(PhysAddr::new(first.start_address().as_u64() + (i << 12))));
                }
            }
            self.pop()
        }
    }

    /// Keeps a page that comes back. If there is no room, `less` gets [`PER_CPU_POOL_BATCH`] others.
    ///
    /// # Safety
    /// Nobody else uses this pool, and nobody uses this page any more.
    unsafe fn keep(&self, frame: Frame, less: impl FnMut(Frame)) {
        // SAFETY: contract of this function.
        unsafe {
            if !self.push(frame) {
                (0..PER_CPU_POOL_BATCH).filter_map(|_| self.pop()).for_each(less);
                self.push(frame);
            }
        }
    }
}

static POOLS: [FramePool; MAX_CPUS] = [const { FramePool::new() }; MAX_CPUS];

/// False until every CPU knows its number.
#[link_section = ".data.settled"]
static IS_USED: AtomicBool = AtomicBool::new(false);

/// To be called at the end of the boot.
pub fn start() {
    IS_USED.store(true, Ordering::Release);
}

/// Runs `work` with the pool of this CPU. `None` during the boot.
fn with_own<T>(work: impl FnOnce(&FramePool) -> T) -> Option<T> {
    if !IS_USED.load(Ordering::Acquire) {
        return None;
    }
    let _interrupts_off = crate::arch::x86_64::irqs_off();
    Some(work(&POOLS[percpu::current_cpu_id() as usize]))
}

/// A free page for any use. `more`: see [`FramePool::take`].
pub fn take(more: impl FnOnce() -> Option<Frame>) -> Option<Frame> {
    // SAFETY: the pool of this CPU, with its interrupts off.
    with_own(|pool| unsafe { pool.take(more) }).flatten()
}

/// Keeps a page that nobody uses any more. `false` if it is not in order, or if this CPU has no pool yet: the buddy
/// allocator has to look at it. `less`: see [`FramePool::keep`].
pub fn keep(frame: Frame, less: impl FnMut(Frame)) -> bool {
    // In one step: two CPUs could give the same page back at the same time.
    if !IS_USED.load(Ordering::Acquire) {
        return false;
    }
    let entry = FRAME_DESCRIPTORS.get(frame);
    let flags = entry.swap_flags(FrameFlags::FREE);
    if flags.contains(FrameFlags::FREE) || flags.contains(FrameFlags::RESERVED) {
        entry.swap_flags(flags);
        return false;
    }
    // SAFETY: as above, and the caller gives the page.
    with_own(|pool| unsafe { pool.keep(frame, less) }).is_some()
}

/// The memory is full: gives all the pages of this CPU to `back`, and those of the others if it is alone in the kernel.
/// `true` if there were some.
pub fn empty_all(mut back: impl FnMut(Frame)) -> bool {
    if !IS_USED.load(Ordering::Acquire) {
        return false;
    }
    let _interrupts_off = crate::arch::x86_64::irqs_off();
    let me = percpu::current_cpu_id();
    let is_alone = !kernel_lock::is_used() || kernel_lock::owner() == Some(me);
    let mut count = 0;
    for (_, pool) in in_use().iter().enumerate().filter(|&(cpu, _)| is_alone || cpu == me as usize) {
        // SAFETY: the pool of this CPU, or nobody else is in the kernel, where pages are asked for and given back.
        while let Some(frame) = unsafe { pool.pop() } {
            back(frame);
            count += 1;
        }
    }
    count != 0
}

/// The pools of the CPUs that there are. Looking at the others for each page would take longer than giving it.
fn in_use() -> &'static [FramePool] {
    &POOLS[..(crate::arch::x86_64::smp::smp_cpu_count() as usize).clamp(1, MAX_CPUS)]
}

/// Free pages in the hands of all the CPUs.
pub fn count() -> usize {
    in_use().iter().map(|pool| pool.count.load(Ordering::Relaxed)).sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Pages that no other test uses.
    fn page(number: u64) -> Frame {
        Frame::containing(PhysAddr::new(0x1_9000_0000 + number * 4096))
    }

    fn is_free(frame: Frame) -> bool {
        FRAME_DESCRIPTORS.get(frame).flags().contains(FrameFlags::FREE)
    }

    #[test]
    fn pages_go_round_without_the_allocator() {
        let pool = FramePool::new();
        let mut asked = 0;
        // SAFETY: a pool of this test, and pages that nobody uses.
        unsafe {
            let first = pool.take(|| {
                asked += 1;
                Some(page(0))
            });
            assert_eq!(first, Some(page(0)));
            for number in 1..PER_CPU_POOL_BATCH as u64 {
                assert!(is_free(page(number)));
                assert_eq!(pool.take(|| panic!("there are some left")), Some(page(number)));
                assert!(!is_free(page(number)));
            }
            assert_eq!(pool.take(|| None), None);
            // The last one that comes back leaves first.
            pool.keep(page(5), |_| panic!("there is room"));
            pool.keep(page(3), |_| panic!("there is room"));
            assert_eq!([pool.pop(), pool.pop(), pool.pop()], [Some(page(3)), Some(page(5)), None]);
        }
        assert_eq!(asked, 1);
    }

    #[test]
    fn a_full_pool_gives_some_back_and_loses_none() {
        let pool = FramePool::new();
        let mut back = std::vec::Vec::new();
        const COUNT: u64 = 3 * PER_CPU_POOL_SIZE as u64;
        for number in 0..COUNT {
            // SAFETY: a pool of this test, and pages that nobody uses.
            unsafe { pool.keep(page(1000 + number), |frame| back.push(frame)) };
        }
        // Those that go back are no longer marked free: the allocator would refuse them.
        assert!(!back.is_empty() && back.iter().all(|&frame| !is_free(frame)));
        // SAFETY: as above.
        back.extend(core::iter::from_fn(|| unsafe { pool.pop() }));
        back.sort_by_key(|frame| frame.pfn());
        assert!(back.iter().copied().eq((0..COUNT).map(|number| page(1000 + number))));
    }

    #[test]
    fn a_page_given_back_twice_is_refused() {
        let frame = page(9000);
        start();
        FRAME_DESCRIPTORS.get(frame).swap_flags(FrameFlags::FREE);
        assert!(!keep(frame, |_| {}));
        FRAME_DESCRIPTORS.get(frame).swap_flags(FrameFlags::RESERVED);
        assert!(!keep(frame, |_| {}));
        FRAME_DESCRIPTORS.get(frame).swap_flags(FrameFlags::FREE);
    }
}
