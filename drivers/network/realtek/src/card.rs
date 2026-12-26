//! One card, from its reset to its packets.

use crate::chip::{Chip, Family};
use crate::ring::{Ring, FIRST, LAST, MAX_SLOTS};
use crate::{regs, Registers};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum CardError {
    /// It does not end its reset.
    Stuck,
    /// It has no address of its own.
    NoAddress,
}

/// Buffers of a page each, for the card.
#[derive(Clone, Copy)]
pub struct Pool {
    pub received: u64,
    pub sent: u64,
    /// Where a packet starts in its page. A multiple of 8.
    pub offset: u64,
    /// At least 8.
    pub count: usize,
}

const PAGE: u64 = 4096;
/// Largest packet with its tag and its checksum, and what the card may write in a buffer.
const LARGEST: usize = 1522;
const BUFFER: u32 = 2048;
const CHECKSUM: usize = 4;
const SMALLEST: usize = 14;

pub struct Card<R: Registers> {
    registers: R,
    chip: Chip,
    receive: Ring,
    send: Ring,
    pool: Option<Pool>,
    /// Next slot that the card fills, next one that it is given, and first one that it has not finished.
    filled: usize,
    given: usize,
    finished: usize,
    /// Which buffer each slot sends.
    sending: [u16; MAX_SLOTS],
    /// Received packets that the network server still reads, one bit each.
    read: u64,
}

impl<R: Registers> Card<R> {
    /// Resets the card, which then no longer touches the memory of whoever had it before.
    pub fn reset(registers: R, family: Family) -> Result<Stopped<R>, CardError> {
        registers.write16(regs::INTERRUPTS_WANTED, 0);
        registers.write8(regs::COMMAND, regs::RESET);
        let is_reset = (0..1000).any(|_| {
            registers.pause_us(100);
            registers.read8(regs::COMMAND) & regs::RESET == 0
        });
        if is_reset { Ok(Stopped { registers, family }) } else { Err(CardError::Stuck) }
    }

    /// Its Ethernet address.
    pub fn address(&self) -> [u8; 6] {
        address(&self.registers)
    }

    /// Slots in use.
    fn slots(&self) -> usize {
        self.pool.map_or(0, |pool| pool.count.min(MAX_SLOTS))
    }

    /// Starts to receive and to send with these buffers, and forgets the former ones.
    pub fn use_pool(&mut self, pool: Pool) {
        assert!(pool.offset % 8 == 0 && pool.offset + u64::from(BUFFER) <= PAGE && pool.count >= 8);
        let registers = &self.registers;
        registers.write16(regs::INTERRUPTS_WANTED, 0);
        registers.write8(regs::COMMAND, 0);
        registers.pause_us(100);
        (self.filled, self.given, self.finished, self.read) = (0, 0, 0, 0);
        self.pool = Some(pool);
        for slot in 0..MAX_SLOTS {
            self.receive.keep(slot);
            self.send.keep(slot);
        }
        (0..self.slots()).for_each(|slot| self.offer(slot, &pool));
        self.program();
    }

    fn program(&self) {
        let (registers, chip) = (&self.registers, &self.chip);
        registers.write8(regs::LOCK, regs::UNLOCKED);
        let (kept, set) = chip.mode;
        registers.write16(regs::MODE, registers.read16(regs::MODE) & kept | set);
        if chip.has_limit {
            registers.write16(regs::MAX_RECEIVED, LARGEST as u16 + 1);
        }
        for (register, ring) in [(regs::SEND_RING, &self.send), (regs::RECEIVE_RING, &self.receive)] {
            // The card takes the address when its low half is written.
            registers.write32(register + 4, (ring.bus() >> 32) as u32);
            registers.write32(register, ring.bus() as u32);
        }
        if chip.has_gate {
            const CLOSED: u32 = 1 << 19;
            registers.write32(regs::MISC, registers.read32(regs::MISC) & !CLOSED);
        }
        registers.write8(regs::COMMAND, regs::RECEIVER_ON | regs::SENDER_ON);
        const GAP: u32 = 3 << 24;
        const BURST: u32 = 7 << 8;
        registers.write32(regs::SEND_CONFIG, GAP | BURST);
        // Every multicast address: IPv6 needs several.
        registers.write32(regs::MULTICAST, u32::MAX);
        registers.write32(regs::MULTICAST + 4, u32::MAX);
        const BROADCAST_MULTICAST_AND_OWN: u32 = 0b1110;
        registers.write32(regs::RECEIVE_CONFIG, chip.receive | BROADCAST_MULTICAST_AND_OWN);
        registers.write8(regs::LOCK, 0);
        self.causes();
        registers.write16(regs::INTERRUPTS_WANTED, INTERRUPTS);
    }

    /// Why the card interrupts. It lets go of its line.
    pub fn causes(&self) -> u16 {
        let causes = self.registers.read16(regs::INTERRUPTS_SEEN);
        // `0xFFFF`: the card is gone.
        if causes != 0 && causes != u16::MAX {
            self.registers.write16(regs::INTERRUPTS_SEEN, causes);
        }
        causes
    }

    /// The next packet: its buffer, that the card does not have any more until [`Self::release`], and its size.
    pub fn receive(&mut self) -> Option<(u16, u16)> {
        /// Reception error, on the RTL8139C+.
        const ERROR: u32 = 1 << 20;
        const SIZE: u32 = 0x1FFF;
        // A packet that is refused must not keep the others waiting for ever.
        for _ in 0..self.slots() {
            let slot = self.filled;
            if self.read & 1 << slot != 0 {
                return None; // once around the ring: the network server still has this one
            }
            let state = self.receive.state(slot)?;
            self.filled = (slot + 1) % self.slots();
            let size = (state & SIZE) as usize;
            let is_whole = state & (FIRST | LAST) == FIRST | LAST;
            let is_good = state & ERROR << self.chip.shift == 0;
            if is_whole && is_good && (SMALLEST + CHECKSUM..=LARGEST).contains(&size) {
                self.read |= 1 << slot;
                return Some((slot as u16, (size - CHECKSUM) as u16));
            }
            self.offer(slot, &self.pool?);
        }
        None
    }

    /// Gives a buffer back to the card. False if [`Self::receive`] has not given it.
    pub fn release(&mut self, buffer: u16) -> bool {
        let slot = usize::from(buffer);
        let Some(pool) = self.pool.filter(|_| slot < MAX_SLOTS && self.read & 1 << slot != 0) else {
            return false;
        };
        self.read &= !(1 << slot);
        self.offer(slot, &pool);
        true
    }

    fn offer(&self, slot: usize, pool: &Pool) {
        self.receive.give(slot, self.slots() - 1, pool.received + slot as u64 * PAGE + pool.offset, BUFFER);
    }

    /// Sends `size` bytes of a buffer. If it does not start, the buffer stays with the caller.
    pub fn send(&mut self, buffer: u16, size: u16) -> Sending {
        let Some(pool) = self.pool.filter(|pool| usize::from(buffer) < pool.count) else { return Sending::Refused };
        if !(SMALLEST..=LARGEST - CHECKSUM).contains(&usize::from(size)) {
            return Sending::Refused;
        }
        let next = (self.given + 1) % MAX_SLOTS;
        if next == self.finished {
            return Sending::Full;
        }
        self.sending[self.given] = buffer;
        let address = pool.sent + u64::from(buffer) * PAGE + pool.offset;
        self.send.give(self.given, MAX_SLOTS - 1, address, FIRST | LAST | u32::from(size));
        self.given = next;
        const NORMAL_PRIORITY: u8 = 1 << 6;
        self.registers.write8(self.chip.send_now, NORMAL_PRIORITY);
        Sending::Started
    }

    /// The next buffer that the card has finished to send.
    pub fn sent(&mut self) -> Option<u16> {
        if self.finished == self.given {
            return None;
        }
        self.send.state(self.finished)?;
        let buffer = self.sending[self.finished];
        self.finished = (self.finished + 1) % MAX_SLOTS;
        Some(buffer)
    }
}

/// What becomes of a packet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sending {
    Started,
    /// The ring has no place left: later.
    Full,
    /// There is no such buffer, or no such size.
    Refused,
}

/// Received, sent, errors, no buffer left, and a change of the link.
const INTERRUPTS: u16 = 0b111_1111;

/// A card after its reset: it does nothing until [`Self::start`].
pub struct Stopped<R: Registers> {
    registers: R,
    family: Family,
}

impl<R: Registers> Stopped<R> {
    pub fn start(self, receive: Ring, send: Ring) -> Result<Card<R>, CardError> {
        let mac = address(&self.registers);
        const MULTICAST: u8 = 1;
        if mac == [0; 6] || mac[0] & MULTICAST != 0 {
            return Err(CardError::NoAddress);
        }
        let chip = Chip::of(self.family, &self.registers);
        // Without an answer of the PHY, the link may still be there: the firmware has used it.
        chip.start_link(&self.registers);
        Ok(Card {
            registers: self.registers,
            chip,
            receive,
            send,
            pool: None,
            filled: 0,
            given: 0,
            finished: 0,
            sending: [0; MAX_SLOTS],
            read: 0,
        })
    }
}

fn address<R: Registers>(registers: &R) -> [u8; 6] {
    core::array::from_fn(|i| registers.read8(regs::MAC + i))
}

#[cfg(test)]
#[path = "tests.rs"]
mod tests;
