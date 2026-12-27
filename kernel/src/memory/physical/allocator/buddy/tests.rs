//! Machines with memory on both sides of 4 GiB.

extern crate std;

use super::*;
use std::boxed::Box;
use std::collections::BTreeSet;
use std::sync::OnceLock;
use std::vec;

const MIB: u64 = 1 << 20;
const GIB: u64 = 1 << 30;
const PAGE: u64 = PAGE_SIZE as u64;

/// The memory of the machines of these tests: 5 GiB, of which the host only gives the pages that are written.
pub(super) fn physmap() -> usize {
    static MEMORY: OnceLock<usize> = OnceLock::new();
    *MEMORY.get_or_init(|| {
        // With a larger alignment, the library writes all the zeros itself.
        let layout = std::alloc::Layout::from_size_align(5 * GIB as usize + PAGE_SIZE, 16).unwrap();
        // SAFETY: a layout that is not empty; never given back.
        let memory = unsafe { std::alloc::alloc_zeroed(layout) };
        assert!(!memory.is_null());
        (memory as usize).next_multiple_of(PAGE_SIZE)
    })
}

/// A machine with these pieces of memory. Two machines must not have the same pages: the table of pages is
/// common to all.
fn machine(pieces: &[(u64, u64)]) -> &'static GlobalBuddyAllocator {
    let machine = Box::leak(Box::new(GlobalBuddyAllocator::new()));
    let zones = [(ZoneType::Dma32, 0, 4 * GIB), (ZoneType::Normal, 4 * GIB, 5 * GIB)];
    for (zone, start, end) in zones {
        if pieces.iter().any(|&(from, to)| from < end && start < to) {
            let bitmap = vec![0u64; ((end - start) / PAGE / 64) as usize].leak();
            // SAFETY: a leaked bitmap of the right size, and a machine that nobody else has yet.
            unsafe { machine.init_zone(zone, PhysAddr::new(start), PhysAddr::new(end), bitmap.as_mut_ptr(), bitmap.len()) };
        }
    }
    for &(from, to) in pieces {
        // SAFETY: memory of `physmap`, only used by this machine.
        unsafe { machine.add_free_zone_region(PhysAddr::new(from), PhysAddr::new(to)) };
    }
    machine.mark_initialized();
    machine
}

/// Takes pages until there are no more. Returns their addresses, and the last answer.
fn take_all(machine: &GlobalBuddyAllocator, flags: AllocFlags) -> (BTreeSet<u64>, AllocError) {
    let mut taken = BTreeSet::new();
    loop {
        match machine.alloc_pages(0, flags) {
            Ok(frame) => assert!(taken.insert(frame.start_address().as_u64()), "given twice"),
            Err(refusal) => return (taken, refusal),
        }
    }
}

#[test]
fn a_device_never_gets_memory_that_it_cannot_reach() {
    let machine = machine(&[(64 * MIB, 68 * MIB), (4 * GIB, 4 * GIB + 4 * MIB)]);
    let (low, refusal) = take_all(machine, AllocFlags::DMA32);
    assert_eq!((low.len() as u64, refusal), (4 * MIB / PAGE, AllocError::OutOfMemory));
    assert!(low.iter().all(|&address| address < 4 * GIB));
    // There is still plenty above, for the others.
    assert!(machine.alloc_on_node(0, AllocFlags::DMA32, 0).is_err());
    assert_eq!(machine.total_free_frames() as u64, 4 * MIB / PAGE);
}

#[test]
fn programs_leave_the_low_memory_to_devices() {
    let machine = machine(&[(128 * MIB, 130 * MIB), (4 * GIB + 64 * MIB, 4 * GIB + 72 * MIB)]);
    assert_eq!(machine.total_frames() as u64, 10 * MIB / PAGE, "holes are not memory");
    for _ in 0..8 * MIB / PAGE {
        assert!(machine.alloc_pages(0, AllocFlags::NONE).unwrap().start_address().as_u64() >= 4 * GIB);
    }
    // Then they take it as well, up to the last page.
    let (rest, refusal) = take_all(machine, AllocFlags::ZEROED);
    assert_eq!((rest.len() as u64, refusal), (2 * MIB / PAGE, AllocError::OutOfMemory));
    for address in rest {
        machine.free_pages(Frame::containing(PhysAddr::new(address)), 0).unwrap();
    }
    assert_eq!(machine.total_free_frames() as u64, 2 * MIB / PAGE);
    assert!(machine.alloc_pages(9, AllocFlags::DMA32).is_ok(), "the pages are together again");
}

/// It said `NotInitialized`, and the kernel took pages of the boot allocator, that belonged to others.
#[test]
fn a_small_machine_that_is_full_says_so() {
    let machine = machine(&[(192 * MIB, 193 * MIB)]);
    for flags in [AllocFlags::NONE, AllocFlags::DMA32, AllocFlags::ZEROED] {
        assert_eq!(take_all(machine, flags).1, AllocError::OutOfMemory);
        assert_eq!(machine.alloc_on_node(0, flags, 0), Err(AllocError::OutOfMemory));
    }
    assert_eq!(GlobalBuddyAllocator::new().alloc_pages(0, AllocFlags::NONE), Err(AllocError::NotInitialized));
}

#[test]
fn a_large_block_above_4_gib_is_aligned() {
    let machine = machine(&[(4 * GIB + 128 * MIB, 4 * GIB + 192 * MIB)]);
    let sizes = [0, 9, 3, 10, 9, 0, 5];
    let blocks = sizes.map(|order| (machine.alloc_pages(order, AllocFlags::NONE).unwrap(), order));
    for (frame, order) in blocks {
        assert_eq!(frame.start_address().as_u64() % (PAGE << order), 0);
        machine.free_pages(frame, order).unwrap();
    }
    assert_eq!(machine.total_free_frames(), machine.total_frames());
}

/// A device may still write in a page that its driver has pinned: whoever frees it, it does not go to somebody else
/// before it is let go.
#[test]
fn a_pinned_page_is_not_given_back() {
    use crate::memory::physical::frame::descriptor::{FrameFlags, FRAME_DESCRIPTORS};
    let frame = Frame::containing(PhysAddr::new(0x1_A000_0000));
    FRAME_DESCRIPTORS.get(frame).set_flag(FrameFlags::PINNED);
    // There is no allocator here: what reaches it is an error.
    assert_eq!(super::free_page(frame), Ok(()));
    assert!(super::free_page(frame).is_ok(), "asked twice, still kept");
    FRAME_DESCRIPTORS.get(frame).clear_flag(FrameFlags::PINNED);
    assert!(super::free_page(frame).is_err(), "let go, it goes to the allocator");
}
