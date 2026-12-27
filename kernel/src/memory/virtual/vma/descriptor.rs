// kernel/src/memory/virtual/vma/descriptor.rs
//
// VMA (Virtual Memory Area) descriptor.
// Represents a region of a process's virtual address space.
// Layer 0 — no external dependency except `spin`.

use super::shared::SharedPages;
use crate::memory::core::{Frame, PageFlags, VirtAddr};
use alloc::sync::Arc;
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};

// ─────────────────────────────────────────────────────────────────────────────
// VMA FLAGS
// ─────────────────────────────────────────────────────────────────────────────

/// Flags describing the type and properties of a VMA.
#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(transparent)]
pub struct VmaFlags(u32);

impl VmaFlags {
    pub const NONE: VmaFlags = VmaFlags(0);
    pub const READ: VmaFlags = VmaFlags(1 << 0);
    pub const WRITE: VmaFlags = VmaFlags(1 << 1);
    pub const EXEC: VmaFlags = VmaFlags(1 << 2);
    pub const SHARED: VmaFlags = VmaFlags(1 << 3);
    pub const ANONYMOUS: VmaFlags = VmaFlags(1 << 4);
    pub const STACK: VmaFlags = VmaFlags(1 << 5);
    pub const HEAP: VmaFlags = VmaFlags(1 << 6);
    pub const FIXED: VmaFlags = VmaFlags(1 << 7); // Fixed address (MAP_FIXED)
    pub const COW: VmaFlags = VmaFlags(1 << 9); // Active Copy-on-Write
    pub const LOCKED: VmaFlags = VmaFlags(1 << 10); // mlock
    pub const IO: VmaFlags = VmaFlags(1 << 12); // I/O mapping (non-cacheable)
    pub const DONTEXPAND: VmaFlags = VmaFlags(1 << 14); // Non-expandable
    pub const DONTCOPY: VmaFlags = VmaFlags(1 << 16); // Not copied on fork (SignalTcb)
    pub const EXEC_VERIFIED: VmaFlags = VmaFlags(1 << 17); // Verified code backing allowed to execute (S2)
    /// Shared mapping that the process may make writable by itself with `mprotect`.
    pub const MAY_WRITE: VmaFlags = VmaFlags(1 << 18);
    /// Shared mapping of an object opened, granted or sealed read-only: never writable.
    pub const NEVER_WRITE: VmaFlags = VmaFlags(1 << 19);
    /// Anonymous pages that hold what was in a file: new ones would be empty.
    pub const COPY_OF_FILE: VmaFlags = VmaFlags(1 << 20);
    /// That copy could be written: it may not be what is in the file any more.
    pub const CHANGED_COPY: VmaFlags = VmaFlags(1 << 21);
    /// Made by the memory server for the program.
    pub const BY_MEMORY_SERVER: VmaFlags = VmaFlags(1 << 22);
    /// A surface that the display server has granted to the program.
    pub const BY_DISPLAY_SERVER: VmaFlags = VmaFlags(1 << 23);

    pub const fn contains(self, other: VmaFlags) -> bool {
        (self.0 & other.0) == other.0
    }
    #[cfg(test)]
    pub const fn bits(self) -> u32 {
        self.0
    }
    pub const fn without(self, other: VmaFlags) -> VmaFlags {
        VmaFlags(self.0 & !other.0)
    }
    /// Constructs VmaFlags from a raw value.
    pub const fn from_bits(v: u32) -> Self {
        VmaFlags(v)
    }
}

impl core::ops::BitOr for VmaFlags {
    type Output = VmaFlags;
    fn bitor(self, other: VmaFlags) -> VmaFlags {
        VmaFlags(self.0 | other.0)
    }
}

impl core::ops::BitOrAssign for VmaFlags {
    fn bitor_assign(&mut self, other: VmaFlags) {
        self.0 |= other.0;
    }
}

impl core::fmt::Debug for VmaFlags {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "VmaFlags({:#010x})", self.0)
    }
}

/// The answer for a page of a shared mapping of a file that was not there from the start.
pub enum FilePage {
    Here(Frame),
    /// The file ends before: the program may not touch this.
    PastTheEnd,
    NoMemory,
}

/// What a file shows in memory. It is kept as long as an area shows it.
pub trait FilePages: Send + Sync {
    /// Writes a whole page: what the file has at `offset`, and zeros after its end.
    fn fill(&self, offset: u64, page: &mut [u8; crate::memory::core::PAGE_SIZE]);

    /// The page at `offset` that everybody who maps the file sees. `give` provides a page full of zeros.
    fn shared_page(&self, _offset: u64, _give: &dyn Fn() -> Option<Frame>) -> FilePage {
        FilePage::PastTheEnd
    }

    /// Pages that this mapping makes the machine keep.
    fn held_pages(&self) -> u64 {
        0
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// BACKING TYPE (page source)
// ─────────────────────────────────────────────────────────────────────────────

/// Source of pages for a VMA.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum VmaBacking {
    /// Anonymous pages (zero-filled on demand).
    Anonymous = 0,
    /// Memory-mapped file (file-backed).
    File = 1,
    /// Device memory mapping.
    Device = 2,
    /// Directly mapped kernel pages (no demand paging).
    Direct = 3,
    /// Shared memory segment (IPC shared memory).
    Shared = 4,
}

/// Who asks for a change of permissions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProtectBy {
    /// The process, on its own memory.
    Process,
    /// A server allowed to manage the memory of other processes.
    MemoryServer,
}

/// Why a change of permissions failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProtectError {
    NotMapped,
    TooManyVmas,
    Denied,
}

// ─────────────────────────────────────────────────────────────────────────────
// VMA DESCRIPTOR
// ─────────────────────────────────────────────────────────────────────────────

/// Full descriptor of a VMA.
/// This structure is the single source of truth for a region's properties.
///
/// Allocated in the slab allocator (< 2 KiB).
#[repr(C, align(64))]
pub struct VmaDescriptor {
    // ── Virtual limits ──────────────────────────────────────────────────────
    /// Region start (inclusive, aligned to PAGE_SIZE).
    pub start: VirtAddr,
    /// Region end (exclusive, aligned to PAGE_SIZE).
    pub end: VirtAddr,

    // ── Properties ──────────────────────────────────────────────────────────
    pub flags: VmaFlags,
    pub page_flags: PageFlags,
    pub backing: VmaBacking,

    // ── Where the pages come from ────────────────────────────────────────────
    /// The file of a `File` area, or of a `Shared` one that has no `pages`.
    pub file: Option<Arc<dyn FilePages>>,
    /// Offset within the file, or within `pages`.
    pub file_offset: u64,
    /// Where the pages of a `Shared` area come from. `None`: from a file, which has them all.
    pub pages: Option<Arc<SharedPages>>,

    // ── Statistics ──────────────────────────────────────────────────────────
    pub pages_resident: AtomicU32,
    pub pages_swapped: AtomicU32,
    pub page_faults: AtomicU64,
    pub cow_breaks: AtomicU32,

    // ── AVL tree (internal links) ────────────────────────────────────────────
    /// Next node (ascending address order).
    pub(crate) rb_left: *mut VmaDescriptor,
    pub(crate) rb_right: *mut VmaDescriptor,
    pub(crate) rb_height: i32,

    pub _pad: [u8; 4],
}

// SAFETY: VmaDescriptor is a RON (Record Of Non-moveable), protected by
//         the parent address space lock.
unsafe impl Send for VmaDescriptor {}
unsafe impl Sync for VmaDescriptor {}

impl VmaDescriptor {
    /// Creates a VMA descriptor with basic parameters.
    pub const fn new(
        start: VirtAddr,
        end: VirtAddr,
        flags: VmaFlags,
        page_flags: PageFlags,
        backing: VmaBacking,
    ) -> Self {
        VmaDescriptor {
            start,
            end,
            flags,
            page_flags,
            backing,
            file: None,
            file_offset: 0,
            pages: None,
            pages_resident: AtomicU32::new(0),
            pages_swapped: AtomicU32::new(0),
            page_faults: AtomicU64::new(0),
            cow_breaks: AtomicU32::new(0),
            rb_left: core::ptr::null_mut(),
            rb_right: core::ptr::null_mut(),
            rb_height: 1,
            _pad: [0; 4],
        }
    }

    /// Returns the size in bytes of the VMA.
    #[inline]
    pub fn size(&self) -> usize {
        (self.end.as_u64() - self.start.as_u64()) as usize
    }

    /// Returns the number of pages in the VMA.
    #[inline]
    pub fn n_pages(&self) -> usize {
        self.size() / crate::memory::core::PAGE_SIZE
    }

    /// Checks whether the virtual address falls within this VMA.
    #[inline]
    pub fn contains(&self, addr: VirtAddr) -> bool {
        addr.as_u64() >= self.start.as_u64() && addr.as_u64() < self.end.as_u64()
    }

    /// Increments the page fault counter.
    #[inline]
    pub fn record_fault(&self) {
        self.page_faults.fetch_add(1, Ordering::Relaxed);
    }

    /// Increments the CoW break counter.
    #[inline]
    pub fn record_cow_break(&self) {
        self.cow_breaks.fetch_add(1, Ordering::Relaxed);
    }

    /// True if a write here is seen by other address spaces. The pages of a program
    /// (`File`) are not: each process loads its own.
    pub fn is_shared(&self) -> bool {
        self.flags.contains(VmaFlags::SHARED)
            || !matches!(self.backing, VmaBacking::Anonymous | VmaBacking::File)
    }

    /// True if `mprotect` may give this VMA the permissions `perm`.
    pub fn may_get(&self, perm: VmaFlags, by: ProtectBy) -> bool {
        // S2: only code that was verified, and not writable since, is executable.
        let exec = !perm.contains(VmaFlags::EXEC)
            || (self.flags | perm).contains(VmaFlags::EXEC_VERIFIED);
        // Device and DMA memory is only ever mapped writable, for its driver.
        let object =
            self.flags.contains(VmaFlags::SHARED) || self.backing == VmaBacking::Shared;
        let write = !perm.contains(VmaFlags::WRITE)
            || !object
            || match by {
                ProtectBy::Process => self.flags.contains(VmaFlags::MAY_WRITE),
                ProtectBy::MemoryServer => !self.flags.contains(VmaFlags::NEVER_WRITE),
            };
        exec && write
    }

    /// Flags of this VMA once it has the permissions `perm`.
    pub fn flags_with(&self, perm: VmaFlags, by: ProtectBy) -> VmaFlags {
        let all = VmaFlags::READ | VmaFlags::WRITE | VmaFlags::EXEC;
        let flags = self.flags.without(all) | perm;
        let writable = perm.contains(VmaFlags::WRITE);
        let flags = if writable {
            let copy = if flags.contains(VmaFlags::COPY_OF_FILE) { VmaFlags::CHANGED_COPY } else { VmaFlags::NONE };
            flags.without(VmaFlags::EXEC_VERIFIED) | copy
        } else {
            // The fault handler takes COW as a permission to write.
            flags.without(VmaFlags::COW)
        };
        // The memory server decides for the regions it manages: a process cannot take back
        // the right to write that it removed.
        match by {
            ProtectBy::MemoryServer if self.is_shared() && writable => flags | VmaFlags::MAY_WRITE,
            ProtectBy::MemoryServer if self.is_shared() => flags.without(VmaFlags::MAY_WRITE),
            _ => flags,
        }
    }

    /// The part `start..end` of this area, not in any tree yet.
    pub fn part(&self, start: VirtAddr, end: VirtAddr) -> Self {
        let mut part = VmaDescriptor::new(start, end, self.flags, self.page_flags, self.backing);
        part.file.clone_from(&self.file);
        part.file_offset = self.offset_of(start);
        part.pages.clone_from(&self.pages);
        part
    }

    /// Where `address` is in the file, or in `pages`.
    pub fn offset_of(&self, address: VirtAddr) -> u64 {
        self.file_offset + (address.as_u64() - self.start.as_u64())
    }

    /// Clone only the VMA metadata, resetting intrusive tree links.
    pub fn clone_metadata(&self) -> Self {
        let cloned = self.part(self.start, self.end);
        cloned.pages_resident.store(
            self.pages_resident.load(Ordering::Relaxed),
            Ordering::Relaxed,
        );
        cloned.pages_swapped.store(
            self.pages_swapped.load(Ordering::Relaxed),
            Ordering::Relaxed,
        );
        cloned
    }
}

impl core::fmt::Debug for VmaDescriptor {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(
            f,
            "VMA[{:#x}..{:#x} flags={:?} backing={:?}]",
            self.start.as_u64(),
            self.end.as_u64(),
            self.flags,
            self.backing
        )
    }
}
