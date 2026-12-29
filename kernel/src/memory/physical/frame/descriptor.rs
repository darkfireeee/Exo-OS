// kernel/src/memory/physical/frame/descriptor.rs
//
// FrameDesc — descriptor of a physical frame.
// Each physical frame in the system has exactly one associated FrameDesc
// in the global `FRAME_TABLE` array.
// Layer 0 — no external dependencies.

use core::sync::atomic::{AtomicU16, AtomicU32, Ordering};

// ─────────────────────────────────────────────────────────────────────────────
// FRAME FLAGS — frame state and properties
// ─────────────────────────────────────────────────────────────────────────────

/// State flags of a physical frame.
/// Represented on 16 bits to fit inside FrameDesc.
#[repr(transparent)]
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub struct FrameFlags(u16);

impl FrameFlags {
    /// Free frame (not allocated).
    pub const FREE: FrameFlags = FrameFlags(1 << 0);
    /// Frame locked in RAM (do not swap/migrate).
    pub const PINNED: FrameFlags = FrameFlags(1 << 4);
    /// A pinned page that its owner has given back: it goes to the machine when it is let go.
    pub const ORPHAN: FrameFlags = FrameFlags(1 << 5);
    /// The kernel that was there before has left something in it (`exophoenix/heritage/`): given to nobody until it is read.
    pub const KEPT: FrameFlags = FrameFlags(1 << 6);
    /// With [`Self::KEPT`]: several programs may have it, none of them could write in it.
    pub const KEPT_TO_SHARE: FrameFlags = FrameFlags(1 << 7);
    /// Frame that holds the header of a large kernel allocation (`heap/large/vmalloc.rs`).
    pub const HEAP_HEADER: FrameFlags = FrameFlags(1 << 12);
    /// Frame reserved by firmware/BIOS (never allocated).
    pub const RESERVED: FrameFlags = FrameFlags(1 << 13);

    #[inline(always)]
    pub const fn contains(self, f: FrameFlags) -> bool {
        (self.0 & f.0) == f.0
    }

    #[inline(always)]
    pub const fn bits(self) -> u16 {
        self.0
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// FRAME DESCRIPTOR
// ─────────────────────────────────────────────────────────────────────────────

// ─────────────────────────────────────────────────────────────────────────────
// GLOBAL TABLE — what the kernel knows of each page of memory
// ─────────────────────────────────────────────────────────────────────────────
//
// One entry for each page, from address 0 to the end of the memory: 8 bytes for 4 KiB. The boot code takes
// the room in the memory itself, so that the table is as large as the machine needs.

use crate::memory::core::types::{Frame, PhysAddr};
use crate::memory::core::PAGE_SIZE;
use core::sync::atomic::{AtomicPtr, AtomicUsize};

/// What the kernel knows of a page. All zeros: nothing.
#[repr(C)]
pub struct FrameDescEntry {
    flags: AtomicU16,
    /// Programs that share this page since a `fork`, 0 if it was never shared. See `memory/cow/tracker.rs`.
    pub(in crate::memory) sharers: AtomicU32,
}

const _: () = assert!(core::mem::size_of::<FrameDescEntry>() == 8);

impl FrameDescEntry {
    const fn new() -> Self {
        FrameDescEntry { flags: AtomicU16::new(0), sharers: AtomicU32::new(0) }
    }

    /// Returns current flags.
    #[inline(always)]
    pub fn flags(&self) -> FrameFlags {
        FrameFlags(self.flags.load(Ordering::Relaxed))
    }

    /// Sets a flag.
    #[inline(always)]
    pub fn set_flag(&self, f: FrameFlags) {
        self.flags.fetch_or(f.bits(), Ordering::Relaxed);
    }

    /// Clears a flag.
    #[inline(always)]
    pub fn clear_flag(&self, f: FrameFlags) {
        self.flags.fetch_and(!f.bits(), Ordering::Relaxed);
    }

    /// For who frees a page: `true` if it is pinned, and then stays where it is until [`Self::unpin`].
    #[inline]
    pub fn keep_if_pinned(&self) -> bool {
        let is_pinned = self.flags().contains(FrameFlags::PINNED);
        if is_pinned {
            self.set_flag(FrameFlags::ORPHAN);
        }
        is_pinned
    }

    /// Lets a page go. `true` if nobody else has it any more: the caller frees it.
    #[inline]
    pub fn unpin(&self) -> bool {
        let both = FrameFlags::PINNED.bits() | FrameFlags::ORPHAN.bits();
        FrameFlags(self.flags.fetch_and(!both, Ordering::AcqRel)).contains(FrameFlags::ORPHAN)
    }

    /// Replaces flags entirely (returns old ones).
    #[inline(always)]
    pub fn swap_flags(&self, new: FrameFlags) -> FrameFlags {
        FrameFlags(self.flags.swap(new.bits(), Ordering::AcqRel))
    }
}

pub struct FrameDescriptorTable {
    entries: AtomicPtr<FrameDescEntry>,
    count: AtomicUsize,
}

impl FrameDescriptorTable {
    /// Bytes for a machine whose memory ends at `end`.
    pub const fn size_for(end: u64) -> u64 {
        end.div_ceil(PAGE_SIZE as u64) * core::mem::size_of::<FrameDescEntry>() as u64
    }

    /// Puts the table in place.
    ///
    /// # Safety
    /// `entries` is valid for `count` entries for ever, full of zeros, and nobody else uses it. Called once,
    /// before the other processors start.
    pub unsafe fn init(&self, entries: *mut FrameDescEntry, count: usize) {
        self.entries.store(entries, Ordering::Release);
        self.count.store(count, Ordering::Release);
    }

    /// Gives each entry to `see`.
    #[cfg(not(test))]
    pub fn each(&self, see: &mut dyn FnMut(&FrameDescEntry)) {
        (0..self.count.load(Ordering::Acquire) as u64).filter_map(|page| self.find(Frame::from_phys_addr(PhysAddr::new(page * PAGE_SIZE as u64)))).for_each(see);
    }

    /// The entry of a page, None if it is not memory: the registers of a device, for example.
    #[inline]
    pub fn find(&self, frame: Frame) -> Option<&FrameDescEntry> {
        let index = frame.pfn() as usize;
        // SAFETY: inside the table (contract of `init`), and only made of atomics.
        (index < self.count.load(Ordering::Acquire)).then(|| unsafe { &*self.entries.load(Ordering::Acquire).add(index) })
    }

    /// The entry of a page. All that is not memory shares a single one, for which nothing is ever noted.
    #[inline]
    pub fn get(&self, frame: Frame) -> &FrameDescEntry {
        static NOT_MEMORY: FrameDescEntry = FrameDescEntry::new();
        self.find(frame).unwrap_or_else(|| {
            NOT_MEMORY.flags.store(0, Ordering::Relaxed);
            &NOT_MEMORY
        })
    }
}

#[cfg(not(test))]
#[link_section = ".data.settled"]
pub static FRAME_DESCRIPTORS: FrameDescriptorTable =
    FrameDescriptorTable { entries: AtomicPtr::new(core::ptr::null_mut()), count: AtomicUsize::new(0) };

/// The tests have a memory of 8 GiB, of which the host only gives what they touch.
#[cfg(test)]
pub static FRAME_DESCRIPTORS: FrameDescriptorTable = {
    const COUNT: usize = 1 << 21;
    static ENTRIES: [FrameDescEntry; COUNT] = [const { FrameDescEntry::new() }; COUNT];
    FrameDescriptorTable { entries: AtomicPtr::new((&raw const ENTRIES).cast_mut().cast()), count: AtomicUsize::new(COUNT) }
};
