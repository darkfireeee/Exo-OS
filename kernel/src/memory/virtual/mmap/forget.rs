//! What `madvise` changes: with `MADV_DONTNEED`, the pages of a program go back to the machine and its areas stay. The
//! next touch makes new pages, empty or read from the program again.

use crate::memory::core::VirtAddr;
use crate::memory::virt::address_space::UserAddressSpace;
use crate::memory::virt::vma::{VmaBacking, VmaDescriptor, VmaFlags};

use super::munmap_shootdown::{end_of_piece, unmap_and_shootdown_range};
use super::{get_current_user_as, MmapError};

/// What becomes of the pages of an area that is not needed any more.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Fate {
    Go,
    Stay,
    Refused,
}

fn fate(flags: VmaFlags, backing: VmaBacking) -> Fate {
    match backing {
        // Of a device, or held for it.
        VmaBacking::Device | VmaBacking::Direct => Fate::Refused,
        _ if flags.contains(VmaFlags::LOCKED) => Fate::Refused,
        // The content is that of the object, whoever looks at it.
        VmaBacking::Shared => Fate::Stay,
        _ if flags.contains(VmaFlags::SHARED) => Fate::Stay,
        // The copy was made once: empty pages would take the place of the file. What the program has written there
        // should go, and it has to know that it does not.
        _ if flags.contains(VmaFlags::CHANGED_COPY) => Fate::Refused,
        _ if flags.contains(VmaFlags::COPY_OF_FILE) => Fate::Stay,
        VmaBacking::Anonymous | VmaBacking::File => Fate::Go,
    }
}

fn current<'a>() -> Result<&'a UserAddressSpace, MmapError> {
    let space = get_current_user_as().ok_or(MmapError::NoAddressSpace)?;
    // SAFETY: that of the current process, which lives as long as the system call.
    Ok(unsafe { &*space })
}

/// Goes through the areas of `start..end`, two ends of pages of the current process. `forgets`: their pages go.
/// `NotMapped`: there is a hole, and the rest is done. `pause` is called between two pieces.
pub fn do_madvise(start: u64, end: u64, forgets: bool, pause: &dyn Fn()) -> Result<(), MmapError> {
    let space = current()?;
    let last = VirtAddr::new(end);
    let (mut cursor, mut has_hole) = (start, false);
    while cursor < end {
        let Some((from, to, flags, backing)) = space.next_area(VirtAddr::new(cursor), last) else {
            has_hole = true;
            break;
        };
        has_hole |= from.as_u64() > cursor;
        cursor = to.as_u64();
        if forgets {
            match fate(flags, backing) {
                Fate::Go => {
                    cursor = end_of_piece(space, from.as_u64(), to.as_u64());
                    unmap_and_shootdown_range(space, from, VirtAddr::new(cursor), backing);
                    // The areas may change meanwhile: they are looked for again.
                    pause();
                }
                Fate::Stay => {}
                Fate::Refused => return Err(MmapError::InvalidAddress),
            }
        }
    }
    if has_hole { Err(MmapError::NotMapped) } else { Ok(()) }
}

/// The area at `address` holds the copy of a file, that the program may write or not.
pub fn mark_copy_of_file(address: u64, can_write: bool) -> Result<(), MmapError> {
    let changed = if can_write { VmaFlags::CHANGED_COPY } else { VmaFlags::NONE };
    let is_marked = current()?.set_vma_flags(VirtAddr::new(address), VmaFlags::COPY_OF_FILE | changed);
    if is_marked { Ok(()) } else { Err(MmapError::NotMapped) }
}

/// The area at `new`, that can be written, holds a copy of the `len` bytes at `old`: that of a file if some of them come from one.
pub fn mark_as(old: u64, len: usize, new: u64) -> Result<(), MmapError> {
    let is_plain = |vma: &VmaDescriptor| vma.backing == VmaBacking::Anonymous && fate(vma.flags, vma.backing) == Fate::Go;
    let end = VirtAddr::new(old + len as u64);
    if current()?.every_vma_in(VirtAddr::new(old), end, is_plain) { Ok(()) } else { mark_copy_of_file(new, true) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::core::PageFlags;
    use crate::memory::virt::vma::ProtectBy;

    #[test]
    fn only_pages_that_can_be_made_again_go() {
        const RW: VmaFlags = VmaFlags::from_bits(VmaFlags::READ.bits() | VmaFlags::WRITE.bits());
        let all = [
            (RW | VmaFlags::ANONYMOUS, VmaBacking::Anonymous, Fate::Go),
            (RW | VmaFlags::ANONYMOUS | VmaFlags::COW, VmaBacking::Anonymous, Fate::Go),
            (VmaFlags::ANONYMOUS, VmaBacking::Anonymous, Fate::Go),
            (RW | VmaFlags::STACK, VmaBacking::Anonymous, Fate::Go),
            // The program itself: `.data` and `.text`.
            (RW, VmaBacking::File, Fate::Go),
            (VmaFlags::READ | VmaFlags::EXEC, VmaBacking::File, Fate::Go),
            (VmaFlags::READ | VmaFlags::COPY_OF_FILE, VmaBacking::Anonymous, Fate::Stay),
            (RW | VmaFlags::COPY_OF_FILE | VmaFlags::CHANGED_COPY, VmaBacking::Anonymous, Fate::Refused),
            (VmaFlags::READ | VmaFlags::COPY_OF_FILE | VmaFlags::CHANGED_COPY, VmaBacking::Anonymous, Fate::Refused),
            (RW | VmaFlags::SHARED, VmaBacking::Shared, Fate::Stay),
            (RW | VmaFlags::SHARED, VmaBacking::Anonymous, Fate::Stay),
            (RW | VmaFlags::LOCKED, VmaBacking::Anonymous, Fate::Refused),
            (RW | VmaFlags::LOCKED, VmaBacking::Direct, Fate::Refused),
            (RW | VmaFlags::IO, VmaBacking::Device, Fate::Refused),
        ];
        for (flags, backing, expected) in all {
            assert_eq!(fate(flags, backing), expected, "{flags:?} {backing:?}");
        }
    }

    /// A copy that could be written once is never taken for the file again.
    #[test]
    fn a_copy_of_a_file_remembers_that_it_could_change() {
        let copy = |flags| VmaDescriptor::new(VirtAddr::new(0), VirtAddr::new(4096), flags, PageFlags::USER_DATA, VmaBacking::Anonymous);
        let read_only = VmaFlags::READ | VmaFlags::COPY_OF_FILE;
        let writable = copy(read_only).flags_with(VmaFlags::READ | VmaFlags::WRITE, ProtectBy::Process);
        let closed = copy(writable).flags_with(VmaFlags::READ, ProtectBy::Process);
        for (flags, expected) in [(read_only, Fate::Stay), (writable, Fate::Refused), (closed, Fate::Refused)] {
            assert_eq!(fate(flags, VmaBacking::Anonymous), expected, "{flags:?}");
        }
        assert_eq!(copy(VmaFlags::READ).flags_with(VmaFlags::WRITE, ProtectBy::Process), VmaFlags::WRITE);
    }
}
