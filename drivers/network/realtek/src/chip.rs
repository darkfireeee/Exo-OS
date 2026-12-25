//! What differs from one card to another.

use crate::{regs, Registers};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Family {
    /// RTL8139C+, 100 Mbit/s.
    Fast,
    /// RTL8169, RTL8168, RTL8111 and RTL8101, whose exact version is in the registers.
    Gigabit,
}

impl Family {
    /// The family of a PCI card of Realtek (vendor 0x10EC), and which memory window has its registers.
    pub fn of(device: u16, revision: u8) -> Option<(Self, usize)> {
        match device {
            // Older revisions have no ring of descriptors.
            0x8139 if revision >= 0x20 => Some((Self::Fast, 1)),
            0x8169 | 0x8167 => Some((Self::Gigabit, 1)),
            0x8168 | 0x8161 | 0x8136 => Some((Self::Gigabit, 2)),
            _ => None,
        }
    }
}

/// What to write in the registers of one card.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct Chip {
    /// Register that says "there is a packet to send".
    pub send_now: usize,
    /// How the receiver takes the bus and fills its memory.
    pub receive: u32,
    /// Bits of `MODE` that stay as the card had them, and those that are set.
    pub mode: (u16, u16),
    /// The largest packet is in a register.
    pub has_limit: bool,
    pub phy: Phy,
    /// The receiver is behind a gate, closed after a reset.
    pub has_gate: bool,
    /// Where the bits that describe a received packet start, compared with the RTL8139C+.
    pub shift: u32,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Phy {
    /// Ready after the reset of the card.
    Ready,
    /// Its registers have numbers.
    Numbered,
    /// Its registers have addresses in a larger space (from the RTL8168G on, 2013).
    Addressed,
}

/// Bursts without limit, and no wait for a full packet.
const BURST: u32 = 7 << 8;
const NO_THRESHOLD: u32 = 7 << 13;

impl Chip {
    pub fn of<R: Registers>(family: Family, registers: &R) -> Self {
        const SEVERAL_AT_ONCE: u32 = 1 << 14;
        const INTERRUPT_EARLY: u32 = 1 << 15;
        const NEVER_EARLY: u32 = 1 << 11;
        if family == Family::Fast {
            const SENDER: u16 = 1;
            const RECEIVER: u16 = 1 << 1;
            const SEVERAL_READS: u16 = 1 << 3;
            return Self {
                send_now: 0xD9,
                receive: NO_THRESHOLD | BURST,
                mode: (0, SENDER | RECEIVER | SEVERAL_READS),
                has_limit: false,
                phy: Phy::Ready,
                has_gate: false,
                shift: 0,
            };
        }
        // Normal mode, and what the memory of the card says of the checksums and of the interrupts.
        const KEPT: u16 = 1 << 13 | 0b11;
        let version = registers.read32(regs::SEND_CONFIG) >> 20 & 0x7CF;
        let (receive, phy, has_gate) = match version {
            0x4C0.. => (INTERRUPT_EARLY | SEVERAL_AT_ONCE | NEVER_EARLY | BURST, Phy::Addressed, true),
            0x2C8 | 0x3C0..=0x3CF | 0x480 | 0x481 => (INTERRUPT_EARLY | SEVERAL_AT_ONCE | BURST, Phy::Numbered, false),
            0x280..=0x2C7 | 0x488 => (INTERRUPT_EARLY | BURST, Phy::Numbered, false),
            _ => (NO_THRESHOLD | BURST, Phy::Numbered, false),
        };
        Self { send_now: 0x38, receive, mode: (KEPT, 0), has_limit: true, phy, has_gate, shift: 1 }
    }

    /// Wakes the PHY up, and has it agree on a speed with the other side.
    pub fn start_link<R: Registers>(&self, registers: &R) -> bool {
        /// Agree on a speed, from the start; not asleep.
        const START: u32 = 1 << 12 | 1 << 9;
        const WRITE: u32 = 1 << 31;
        const PAGE: u32 = 31;
        const CONTROL_ADDRESS: u32 = 0xA400;
        let write = |register, order: u32| {
            registers.write32(register, WRITE | order);
            let is_done = (0..200).any(|_| {
                registers.pause_us(25);
                registers.read32(register) & WRITE == 0
            });
            registers.pause_us(20);
            is_done
        };
        match self.phy {
            Phy::Ready => true,
            Phy::Numbered => write(regs::PHY, PAGE << 16) && write(regs::PHY, START),
            Phy::Addressed => write(regs::PHY_BY_ADDRESS, CONTROL_ADDRESS << 15 | START),
        }
    }
}
