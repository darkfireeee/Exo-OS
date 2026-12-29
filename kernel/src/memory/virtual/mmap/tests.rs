//! Unit tests for `memory::virt::mmap`.

use alloc::boxed::Box;

use crate::memory::core::{Frame, PageFlags, PhysAddr, VirtAddr, PAGE_SIZE};
use crate::memory::integrity::guard_pages::{is_guard_pte, GUARD_PTE_VALUE};
use crate::memory::virt::address_space::UserAddressSpace;
use crate::memory::virt::page_table::PageTableEntry;
use crate::memory::virt::vma::{ProtectBy, ProtectError, VmaBacking, VmaDescriptor, VmaFlags};

use super::anon_shared::{insert_vma_replacing_fixed, resolve_mmap_range};
use super::mprotect::{do_mprotect_in_as_inner, resolve_mprotect_pte_flags};
use super::{
    do_mprotect_in_as, prot_to_page_flags, shared_vma_flags, MmapError, MAP_FIXED,
    MAP_FIXED_NOREPLACE, MAP_SHARED, PROT_EXEC, PROT_READ, PROT_WRITE,
};

#[test]
fn prot_none_flags_omit_present_and_preserve_frame_and_cow_roundtrip() {
    let none_flags = prot_to_page_flags(0);
    assert!(none_flags.contains(PageFlags::PROT_NONE));
    assert!(none_flags.contains(PageFlags::USER));
    assert!(none_flags.contains(PageFlags::NO_EXECUTE));
    assert!(!none_flags.contains(PageFlags::PRESENT));
    assert!(!none_flags.contains(PageFlags::WRITABLE));

    let rw_flags = prot_to_page_flags(PROT_READ | PROT_WRITE);
    assert!(rw_flags.contains(PageFlags::PRESENT));
    assert!(rw_flags.contains(PageFlags::USER));
    assert!(rw_flags.contains(PageFlags::WRITABLE));
    assert!(rw_flags.contains(PageFlags::NO_EXECUTE));
    assert!(!rw_flags.contains(PageFlags::PROT_NONE));

    let frame = Frame::containing(PhysAddr::new(0x40_000));
    let rw_cow_entry = PageTableEntry::from_page_flags(
        frame,
        PageFlags::PRESENT | PageFlags::USER | PageFlags::COW | PageFlags::NO_EXECUTE,
    );
    let masked_flags = resolve_mprotect_pte_flags(rw_cow_entry, none_flags, true, false, true);
    assert!(masked_flags.contains(PageFlags::PROT_NONE));
    assert!(masked_flags.contains(PageFlags::COW));
    assert!(!masked_flags.contains(PageFlags::PRESENT));

    let masked_entry = PageTableEntry::from_page_flags(frame, masked_flags);
    assert!(!masked_entry.is_present());
    assert!(masked_entry.is_prot_none());
    assert!(masked_entry.is_cow());
    assert_eq!(masked_entry.frame_or_prot_none(), Some(frame));

    let restored_flags = resolve_mprotect_pte_flags(masked_entry, rw_flags, false, false, true);
    assert!(restored_flags.contains(PageFlags::PRESENT));
    assert!(restored_flags.contains(PageFlags::COW));
    assert!(!restored_flags.contains(PageFlags::WRITABLE));
    assert!(!restored_flags.contains(PageFlags::PROT_NONE));

    let restored_entry = PageTableEntry::from_page_flags(frame, restored_flags);
    assert!(restored_entry.is_present());
    assert!(restored_entry.is_cow());
    assert!(!restored_entry.is_writable());
    assert_eq!(restored_entry.frame_or_prot_none(), Some(frame));
}

#[test]
fn guard_pte_value_distinct_from_prot_none_entry() {
    let frame = Frame::containing(PhysAddr::new(0x50_000));
    let prot_none_entry = PageTableEntry::from_page_flags(frame, prot_to_page_flags(0));
    assert!(prot_none_entry.is_prot_none());
    assert!(!is_guard_pte(prot_none_entry.raw()));
    assert!(is_guard_pte(GUARD_PTE_VALUE));
    assert!(!PageTableEntry::from_raw(GUARD_PTE_VALUE).is_prot_none());
    assert_eq!(prot_none_entry.frame_or_prot_none(), Some(frame));
}

#[test]
fn resolve_mmap_range_and_fixed_noreplace_respect_bounds() {
    let user_as = UserAddressSpace::new(PhysAddr::new(0x1000), 0);
    assert_eq!(
        resolve_mmap_range(&user_as, 0, PAGE_SIZE, MAP_FIXED),
        Err(MmapError::InvalidAddress)
    );
    assert_eq!(
        resolve_mmap_range(&user_as, 0x10001, PAGE_SIZE, MAP_FIXED),
        Err(MmapError::InvalidAddress)
    );
    let (s, e) = resolve_mmap_range(&user_as, 0x2000_0000, PAGE_SIZE * 4, MAP_FIXED).unwrap();
    assert_eq!(s.as_u64(), 0x2000_0000);
    assert_eq!(e.as_u64(), 0x2000_4000);

    let vma = Box::new(VmaDescriptor::new(
        s,
        e,
        VmaFlags::READ | VmaFlags::WRITE | VmaFlags::ANONYMOUS,
        PageFlags::USER_DATA,
        VmaBacking::Anonymous,
    ));
    assert!(unsafe { user_as.insert_vma(Box::into_raw(vma)) });

    let overlap_vma = Box::into_raw(Box::new(VmaDescriptor::new(
        VirtAddr::new(0x2000_1000),
        VirtAddr::new(0x2000_2000),
        VmaFlags::READ | VmaFlags::FIXED | VmaFlags::ANONYMOUS,
        PageFlags::USER | PageFlags::PRESENT | PageFlags::NO_EXECUTE,
        VmaBacking::Anonymous,
    )));
    assert_eq!(
        insert_vma_replacing_fixed(
            &user_as,
            VirtAddr::new(0x2000_1000),
            PAGE_SIZE,
            MAP_FIXED | MAP_FIXED_NOREPLACE,
            overlap_vma,
        ),
        Err(MmapError::Exists)
    );
    assert_eq!(MmapError::Exists.to_kernel_errno(), -17);

    let unmapped = user_as
        .unmap_vma_range_next(VirtAddr::new(0x2000_1000), VirtAddr::new(0x2000_3000))
        .unwrap();
    assert_eq!(
        unmapped.map(|part| (part.start, part.end, part.backing)),
        Some((VirtAddr::new(0x2000_1000), VirtAddr::new(0x2000_3000), VmaBacking::Anonymous))
    );
    // Their pages are still to be taken away, and a fault would find it said.
    assert_eq!(user_as.is_leaving(), Some((VirtAddr::new(0x2000_1000), VirtAddr::new(0x2000_3000), true)));
    user_as.has_left();
    assert_eq!(user_as.is_leaving(), None);
    assert!(user_as.verify_vma_range_covered(VirtAddr::new(0x2000_0000), VirtAddr::new(0x2000_1000)));
    assert!(!user_as.verify_vma_range_covered(VirtAddr::new(0x2000_1000), VirtAddr::new(0x2000_3000)));
    assert!(user_as.verify_vma_range_covered(VirtAddr::new(0x2000_3000), VirtAddr::new(0x2000_4000)));
}

// ─────────────────────────────────────────────────────────────────────────────
// mprotect: what each kind of mapping may become
// ─────────────────────────────────────────────────────────────────────────────

const BASE: u64 = 0x3000_0000;
const READ: VmaFlags = VmaFlags::READ;
const RW: VmaFlags = VmaFlags::from_bits(VmaFlags::READ.bits() | VmaFlags::WRITE.bits());
const RX: VmaFlags = VmaFlags::from_bits(VmaFlags::READ.bits() | VmaFlags::EXEC.bits());

fn at(page: u64) -> VirtAddr {
    VirtAddr::new(BASE + page * PAGE_SIZE as u64)
}

/// Address space with a VMA of 4 pages.
fn space_with(flags: VmaFlags, backing: VmaBacking) -> UserAddressSpace {
    let user_as = UserAddressSpace::new(PhysAddr::new(0x1000), 0);
    add_vma(&user_as, 0, 4, flags, backing);
    user_as
}

fn add_vma(user_as: &UserAddressSpace, first: u64, last: u64, flags: VmaFlags, backing: VmaBacking) {
    let page_flags = prot_to_page_flags(PROT_READ);
    let vma = Box::new(VmaDescriptor::new(at(first), at(last), flags, page_flags, backing));
    // SAFETY: a new descriptor, given to the tree.
    assert!(unsafe { user_as.insert_vma(Box::into_raw(vma)) });
}

/// Changes pages `[first, last)`; returns whether they are shared with other processes.
fn change(
    user_as: &UserAddressSpace,
    first: u64,
    last: u64,
    perm: VmaFlags,
    by: ProtectBy,
) -> Result<bool, ProtectError> {
    let prot = if perm.contains(VmaFlags::WRITE) { PROT_READ | PROT_WRITE } else { PROT_READ };
    user_as
        .protect_vma_range_next(at(first), at(last), prot_to_page_flags(prot), perm, by)
        .map(|done| done.expect("not empty").3)
}

fn has(user_as: &UserAddressSpace, page: u64, flag: VmaFlags) -> bool {
    user_as.every_vma_in(at(page), at(page + 1), |vma| vma.flags.contains(flag))
}

#[test]
fn read_only_object_never_becomes_writable() {
    let flags = shared_vma_flags(PROT_READ, MAP_SHARED, false);
    let user_as = space_with(flags, VmaBacking::Shared);
    // Neither by the process, nor through the memory server, nor for one page.
    for by in [ProtectBy::Process, ProtectBy::MemoryServer] {
        assert_eq!(change(&user_as, 0, 4, RW, by), Err(ProtectError::Denied));
        assert_eq!(change(&user_as, 1, 2, RW, by), Err(ProtectError::Denied));
    }
    let prot = PROT_READ | PROT_WRITE;
    let all = 4 * PAGE_SIZE;
    assert_eq!(
        do_mprotect_in_as_inner(&user_as, BASE, all, prot, false, ProtectBy::Process),
        Err(MmapError::PermissionDenied)
    );
    assert_eq!(do_mprotect_in_as(&user_as, BASE, all, prot), Err(MmapError::PermissionDenied));
    assert_eq!(MmapError::PermissionDenied.to_kernel_errno(), -13);
    // Not after having been unreadable, and the pieces keep the rule.
    assert_eq!(change(&user_as, 1, 2, VmaFlags::NONE, ProtectBy::Process), Ok(true));
    for page in 0..4 {
        assert_eq!(change(&user_as, page, page + 1, RW, ProtectBy::Process), Err(ProtectError::Denied));
        assert!(!has(&user_as, page, VmaFlags::WRITE));
    }
}

#[test]
fn a_range_with_one_read_only_object_is_left_unchanged() {
    let user_as = space_with(READ | VmaFlags::ANONYMOUS, VmaBacking::Anonymous);
    let flags = shared_vma_flags(PROT_READ, MAP_SHARED, false);
    add_vma(&user_as, 4, 6, flags, VmaBacking::Shared);
    assert_eq!(
        do_mprotect_in_as_inner(
            &user_as,
            BASE,
            6 * PAGE_SIZE,
            PROT_READ | PROT_WRITE,
            false,
            ProtectBy::Process
        ),
        Err(MmapError::PermissionDenied)
    );
    assert!(!has(&user_as, 0, VmaFlags::WRITE));
}

#[test]
fn object_open_for_writing_may_become_writable_and_back() {
    let flags = shared_vma_flags(PROT_READ, MAP_SHARED, true);
    let user_as = space_with(flags, VmaBacking::Shared);
    for perm in [RW, READ, RW, VmaFlags::NONE, RW] {
        assert_eq!(change(&user_as, 0, 4, perm, ProtectBy::Process), Ok(true));
        assert_eq!(has(&user_as, 0, VmaFlags::WRITE), perm == RW);
    }
    // A shared mapping made without saying who may write is refused.
    let unknown = space_with(READ | VmaFlags::SHARED, VmaBacking::Shared);
    assert_eq!(change(&unknown, 0, 4, RW, ProtectBy::Process), Err(ProtectError::Denied));
}

#[test]
fn a_process_cannot_undo_what_the_memory_server_decided() {
    let flags = shared_vma_flags(PROT_READ | PROT_WRITE, MAP_SHARED, true);
    let user_as = space_with(flags, VmaBacking::Shared);
    assert_eq!(change(&user_as, 0, 4, READ, ProtectBy::MemoryServer), Ok(true));
    assert_eq!(change(&user_as, 0, 4, RW, ProtectBy::Process), Err(ProtectError::Denied));
    assert_eq!(change(&user_as, 0, 4, RW, ProtectBy::MemoryServer), Ok(true));
    assert_eq!(change(&user_as, 0, 4, READ, ProtectBy::Process), Ok(true));
    assert_eq!(change(&user_as, 0, 4, RW, ProtectBy::Process), Ok(true));
}

#[test]
fn code_made_writable_is_no_longer_verified() {
    let user_as = space_with(RX | VmaFlags::EXEC_VERIFIED, VmaBacking::File);
    // Hidden then shown again: the content has not changed.
    assert_eq!(change(&user_as, 0, 4, READ, ProtectBy::Process), Ok(false));
    assert_eq!(change(&user_as, 0, 4, RX, ProtectBy::Process), Ok(false));
    assert_eq!(change(&user_as, 1, 2, RW, ProtectBy::Process), Ok(false));
    assert_eq!(change(&user_as, 1, 2, RX, ProtectBy::Process), Err(ProtectError::Denied));
    assert_eq!(
        do_mprotect_in_as(&user_as, BASE, 4 * PAGE_SIZE, PROT_READ | PROT_EXEC),
        Err(MmapError::PermissionDenied)
    );
    assert!(has(&user_as, 0, VmaFlags::EXEC_VERIFIED));
    // Data of a program never becomes code.
    let data = space_with(RW, VmaBacking::File);
    assert_eq!(change(&data, 0, 4, RX, ProtectBy::Process), Err(ProtectError::Denied));
}

/// Pages of a program are private: reported as shared, they lost their copy-on-write and
/// were pinned, so a parent and its child wrote to the same page.
#[test]
fn program_data_stays_private() {
    let user_as = space_with(READ, VmaBacking::File);
    assert_eq!(change(&user_as, 0, 4, RW, ProtectBy::Process), Ok(false));
    let pinned = |vma: &VmaDescriptor| vma.page_flags.contains(PageFlags::PINNED);
    assert!(!user_as.every_vma_in(at(0), at(4), pinned));
}

/// After a `fork`, COW alone lets a write through in the fault handler.
#[test]
fn read_only_is_enforced_in_a_forked_child() {
    let user_as = space_with(RW | VmaFlags::ANONYMOUS | VmaFlags::COW, VmaBacking::Anonymous);
    assert_eq!(change(&user_as, 0, 4, READ, ProtectBy::Process), Ok(false));
    assert!(!has(&user_as, 0, VmaFlags::COW));
}

/// Device and DMA memory has no other owner than its driver.
#[test]
fn driver_memory_can_be_made_writable_again() {
    for backing in [VmaBacking::Device, VmaBacking::Direct] {
        let user_as = space_with(RW | VmaFlags::IO, backing);
        assert_eq!(change(&user_as, 0, 4, READ, ProtectBy::Process), Ok(true));
        assert_eq!(change(&user_as, 0, 4, RW, ProtectBy::Process), Ok(true));
    }
}

/// `madvise` goes from area to area, over the holes, and never out of what it was asked for.
#[test]
fn the_next_area_of_a_range() {
    let user_as = space_with(RW | VmaFlags::ANONYMOUS, VmaBacking::Anonymous);
    assert_eq!(change(&user_as, 2, 4, READ, ProtectBy::Process), Ok(false));
    let next = |from, to| user_as.next_area(at(from), at(to)).map(|(start, end, flags, _)| (start, end, flags.contains(VmaFlags::WRITE)));
    assert_eq!(next(0, 4), Some((at(0), at(2), true)));
    assert_eq!(next(1, 3), Some((at(1), at(2), true)));
    assert_eq!(next(2, 3), Some((at(2), at(3), false)));
    assert_eq!(next(3, 9), Some((at(3), at(4), false)));
    assert_eq!(next(4, 9), None);
    assert_eq!(user_as.next_area(VirtAddr::new(BASE - 8 * PAGE_SIZE as u64), at(1)).map(|area| (area.0, area.1)), Some((at(0), at(1))));
}

/// A buffer of a device that moves stays mapped where the kernel does not look when it takes it back.
#[test]
fn the_memory_of_a_device_does_not_move() {
    use crate::memory::virt::vma::{VmaBacking, VmaFlags};
    let may = super::mremap_brk::may_move;
    let rw = VmaFlags::READ | VmaFlags::WRITE;
    assert!(!may(rw | VmaFlags::LOCKED, VmaBacking::Direct));
    assert!(!may(rw | VmaFlags::IO, VmaBacking::Device));
    assert!(may(rw, VmaBacking::Anonymous) && may(rw, VmaBacking::Shared) && may(rw, VmaBacking::File));
}

/// What `RLIMIT_AS` looks at, after areas have come, been cut and gone.
#[test]
fn the_size_of_the_memory_of_a_program_is_counted() {
    let space = UserAddressSpace::new(PhysAddr::new(0), 1);
    let area = |start: u64, end: u64| {
        let area = VmaDescriptor::new(VirtAddr::new(start), VirtAddr::new(end), VmaFlags::READ, PageFlags::USER_DATA, VmaBacking::Anonymous);
        Box::into_raw(Box::new(area))
    };
    // SAFETY: new descriptors, that the tree takes.
    assert!(unsafe { space.insert_vma(area(0x10_000, 0x20_000)) && space.insert_vma(area(0x30_000, 0x32_000)) });
    assert_eq!(space.mapped_bytes(), 0x12_000);
    // Its middle, its end, and the whole of the other one.
    for (start, end, left) in [(0x12_000, 0x14_000, 0x10_000), (0x1f_000, 0x20_000, 0xf_000), (0x30_000, 0x40_000, 0xd_000)] {
        while space.unmap_vma_range_next(VirtAddr::new(start), VirtAddr::new(end)).unwrap().is_some() {}
        assert_eq!(space.mapped_bytes(), left);
    }
    space.forget_areas(&|| ());
    assert_eq!(space.mapped_bytes(), 0);
}

/// The registers of a device are never cached: `mprotect`, there and back, made them ordinary memory.
#[test]
fn the_registers_of_a_device_stay_out_of_the_cache() {
    for caching in [PageFlags::NO_CACHE, PageFlags::WRITE_COMBINING] {
        let space = UserAddressSpace::new(PhysAddr::new(0), 1);
        let flags = PageFlags::USER_DATA | PageFlags::PINNED | caching;
        let area = VmaDescriptor::new(at(0), at(4), RW | VmaFlags::IO, flags, VmaBacking::Device);
        // SAFETY: a new descriptor, that the tree takes.
        assert!(unsafe { space.insert_vma(Box::into_raw(Box::new(area))) });
        for perm in [VmaFlags::NONE, READ, RW] {
            assert_eq!(change(&space, 1, 3, perm, ProtectBy::Process), Ok(true));
            assert!(space.every_vma_in(at(0), at(4), |area| area.page_flags.contains(caching | PageFlags::PINNED)), "{perm:?}");
        }
    }
}
