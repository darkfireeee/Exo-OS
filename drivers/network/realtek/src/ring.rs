//! A ring of descriptors, in memory shared with the card.

use core::ptr::NonNull;
use core::sync::atomic::{fence, Ordering};

/// The RTL8139C+ has 64 descriptors in a ring, the gigabit cards up to 1024.
pub const MAX_SLOTS: usize = 64;
/// Memory of a ring.
pub const RING_BYTES: usize = MAX_SLOTS * 16;

/// The card has the descriptor, and its buffer.
pub(crate) const OWNED: u32 = 1 << 31;
/// The last one of the ring.
const END: u32 = 1 << 30;
/// The packet starts, and ends, in this buffer.
pub(crate) const FIRST: u32 = 1 << 29;
pub(crate) const LAST: u32 = 1 << 28;

/// Four words: state, tag, and address of the buffer.
type Descriptor = [u32; 4];

pub struct Ring {
    slots: NonNull<Descriptor>,
    bus: u64,
}

impl Ring {
    /// # Safety
    /// `memory` is valid for `RING_BYTES` bytes for ever, aligned on 256, only used by this ring, and the card
    /// sees it at `bus`.
    pub unsafe fn new(memory: NonNull<u8>, bus: u64) -> Self {
        let ring = Self { slots: memory.cast(), bus };
        (0..MAX_SLOTS).for_each(|slot| ring.keep(slot));
        ring
    }

    pub(crate) fn bus(&self) -> u64 {
        self.bus
    }

    fn word(&self, slot: usize, word: usize) -> *mut u32 {
        assert!(slot < MAX_SLOTS && word < 4);
        // SAFETY: inside the ring (checked above).
        unsafe { self.slots.as_ptr().add(slot).cast::<u32>().add(word) }
    }

    /// What the card says of this slot, None as long as it has it.
    pub(crate) fn state(&self, slot: usize) -> Option<u32> {
        // SAFETY: a word of the ring.
        let state = unsafe { self.word(slot, 0).read_volatile() };
        // The buffer is read after the state.
        fence(Ordering::Acquire);
        (state & OWNED == 0).then_some(state)
    }

    /// Gives the slot to the card, with a buffer at `address`. `last` is the last slot in use.
    pub(crate) fn give(&self, slot: usize, last: usize, address: u64, state: u32) {
        let end = if slot == last { END } else { 0 };
        for (word, value) in [(1, 0), (2, address as u32), (3, (address >> 32) as u32)] {
            // SAFETY: a word of the ring, that the card does not have.
            unsafe { self.word(slot, word).write_volatile(value) };
        }
        // The card may start as soon as it owns the slot.
        fence(Ordering::Release);
        // SAFETY: as above.
        unsafe { self.word(slot, 0).write_volatile(state | end | OWNED) };
        fence(Ordering::SeqCst);
    }

    /// Takes the slot back, without a buffer.
    pub(crate) fn keep(&self, slot: usize) {
        for word in 0..4 {
            // SAFETY: a word of the ring.
            unsafe { self.word(slot, word).write_volatile(if word == 0 && slot == MAX_SLOTS - 1 { END } else { 0 }) };
        }
    }
}
