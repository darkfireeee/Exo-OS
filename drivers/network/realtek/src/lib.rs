//! Realtek Ethernet cards: the RTL8139C+ of virtual machines, and the gigabit RTL8168 and RTL8111 of many PCs.
//!
//! They have the same rings of descriptors. Everything about them was tried on the first one, with QEMU. What
//! only the gigabit cards need (`chip.rs`) follows their documentation and the drivers of other systems, and
//! was never tried on a real one.
//!
//! The memory of the packets belongs to the network server: this driver only knows its addresses for the card.
//! Slot `i` of the receive ring always has buffer `i`.

#![cfg_attr(not(test), no_std)]

mod card;
mod chip;
mod ring;

pub use card::{Card, CardError, Pool, Sending};
pub use chip::Family;
pub use ring::{Ring, MAX_SLOTS, RING_BYTES};

/// The registers of a card.
pub trait Registers {
    fn read8(&self, at: usize) -> u8;
    fn read16(&self, at: usize) -> u16;
    fn read32(&self, at: usize) -> u32;
    fn write8(&self, at: usize, value: u8);
    fn write16(&self, at: usize, value: u16);
    fn write32(&self, at: usize, value: u32);
    /// Waits for about this long.
    fn pause_us(&self, us: u32);
}

pub(crate) mod regs {
    pub const MAC: usize = 0x00;
    pub const MULTICAST: usize = 0x08;
    pub const SEND_RING: usize = 0x20;
    pub const COMMAND: usize = 0x37;
    pub const INTERRUPTS_WANTED: usize = 0x3C;
    pub const INTERRUPTS_SEEN: usize = 0x3E;
    pub const SEND_CONFIG: usize = 0x40;
    pub const RECEIVE_CONFIG: usize = 0x44;
    pub const LOCK: usize = 0x50;
    pub const PHY: usize = 0x60;
    pub const PHY_BY_ADDRESS: usize = 0xB8;
    pub const MAX_RECEIVED: usize = 0xDA;
    pub const MODE: usize = 0xE0;
    pub const RECEIVE_RING: usize = 0xE4;
    pub const MISC: usize = 0xF0;

    pub const RESET: u8 = 1 << 4;
    pub const RECEIVER_ON: u8 = 1 << 3;
    pub const SENDER_ON: u8 = 1 << 2;
    pub const UNLOCKED: u8 = 0xC0;
}
