//! Rings of transfer request blocks (xHCI 1.2, chapter 4.9): one page each.

use crate::hw::{Dma, PAGE};
use core::sync::atomic::{fence, Ordering};

pub type Trb = [u32; 4];

const ENTRIES: usize = PAGE / 16;
const LINK: u32 = 6 << 10;
const TOGGLE: u32 = 1 << 1;

/// A ring that the driver writes: commands or transfers.
pub struct Ring {
    memory: Dma,
    index: usize,
    cycle: u32,
}

impl Ring {
    pub fn new(memory: Dma) -> Self {
        memory.clear();
        let last = (ENTRIES - 1) * 16;
        memory.write64(last, memory.bus());
        Self { memory, index: 0, cycle: 1 }
    }

    /// Where the controller has to go on, with the cycle bit.
    pub fn position(&self) -> u64 {
        self.memory.bus() + self.index as u64 * 16 | u64::from(self.cycle)
    }

    /// Adds a block and returns its bus address. The controller sees it at once.
    pub fn push(&mut self, trb: Trb) -> u64 {
        let at = self.index * 16;
        for (i, word) in trb.iter().take(3).enumerate() {
            self.memory.write32(at + i * 4, *word);
        }
        fence(Ordering::SeqCst);
        self.memory.write32(at + 12, trb[3] & !1 | self.cycle);
        self.index += 1;
        if self.index == ENTRIES - 1 {
            fence(Ordering::SeqCst);
            self.memory.write32(self.index * 16 + 12, LINK | TOGGLE | self.cycle);
            (self.index, self.cycle) = (0, self.cycle ^ 1);
        }
        self.memory.bus() + at as u64
    }
}

/// The ring that the controller writes.
pub struct EventRing {
    memory: Dma,
    index: usize,
    cycle: u32,
}

impl EventRing {
    pub const ENTRIES: usize = ENTRIES;

    pub fn new(memory: Dma) -> Self {
        memory.clear();
        Self { memory, index: 0, cycle: 1 }
    }

    pub fn position(&self) -> u64 {
        self.memory.bus() + self.index as u64 * 16
    }

    pub fn pop(&mut self) -> Option<Trb> {
        let at = self.index * 16;
        if self.memory.read32(at + 12) & 1 != self.cycle {
            return None;
        }
        fence(Ordering::SeqCst);
        let trb = core::array::from_fn(|i| self.memory.read32(at + i * 4));
        self.index = (self.index + 1) % ENTRIES;
        self.cycle ^= u32::from(self.index == 0);
        Some(trb)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    extern crate std;

    fn page() -> Dma {
        let memory = std::vec![0u64; PAGE / 8].leak().as_mut_ptr().cast();
        // SAFETY: leaked, and only used by this ring.
        unsafe { Dma::new(0x1_0000, memory, PAGE) }
    }

    #[test]
    fn blocks_keep_their_order_over_many_turns() {
        let memory = page();
        let (mut ring, mut index, mut cycle) = (Ring::new(memory), 0, 1);
        for n in 0..2000u32 {
            assert_eq!(ring.position(), 0x1_0000 + index as u64 * 16 | u64::from(cycle));
            assert_eq!(ring.push([n, 1, 2, 7 << 10 | 1]), 0x1_0000 + index as u64 * 16);
            // The controller reads it.
            assert_eq!(memory.read32(index * 16), n);
            assert_eq!(memory.read32(index * 16 + 12), 7 << 10 | cycle);
            index += 1;
            let control = memory.read32(index * 16 + 12);
            if control >> 10 == 6 {
                assert_eq!((memory.read32(index * 16), control & 3), (0x1_0000, 2 | cycle), "link back");
                (index, cycle) = (0, cycle ^ 1);
            }
        }
    }

    #[test]
    fn events_are_read_once() {
        let memory = page();
        let mut events = EventRing::new(memory);
        for n in 0..1000usize {
            assert_eq!(events.pop(), None);
            let (at, cycle) = (n % EventRing::ENTRIES * 16, 1 ^ (n / EventRing::ENTRIES) as u32 & 1);
            memory.write32(at, n as u32);
            memory.write32(at + 12, 32 << 10 | cycle);
            assert_eq!(events.pop().unwrap()[0], n as u32);
        }
    }
}
