use core::sync::atomic::{fence, Ordering};

use crate::regs::{DESC_STATUS_DD, TX_CMD_EOP, TX_CMD_IFCS, TX_CMD_RS};

pub const TX_RING_SIZE: usize = 256;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct TxDesc {
    pub addr: u64,
    pub length: u16,
    pub csum_offset: u8,
    pub cmd: u8,
    pub status: u8,
    pub csum_start: u8,
    pub special: u16,
}

const _: () = assert!(core::mem::size_of::<TxDesc>() == 16);

impl TxDesc {
    pub const fn empty() -> Self {
        Self {
            addr: 0,
            length: 0,
            csum_offset: 0,
            cmd: 0,
            status: DESC_STATUS_DD,
            csum_start: 0,
            special: 0,
        }
    }
}

/// Not a buffer: the packet was that of a `network_server` that is gone.
const NONE: u16 = u16::MAX;

/// The packets that the card sends. One place stays empty: when the end is where the start is, the card has nothing to
/// do.
pub struct TxRing {
    desc: *mut TxDesc,
    first: usize,
    tail: usize,
    buffers: [u16; TX_RING_SIZE],
}

impl TxRing {
    pub const fn empty() -> Self {
        Self { desc: core::ptr::null_mut(), first: 0, tail: 0, buffers: [NONE; TX_RING_SIZE] }
    }

    /// # Safety
    /// `virt` is valid for `TX_RING_SIZE` descriptors for ever, and only used by this ring and the card.
    pub unsafe fn init(&mut self, virt: u64) {
        (self.desc, self.first, self.tail) = (virt as *mut TxDesc, 0, 0);
        for idx in 0..TX_RING_SIZE {
            // SAFETY: inside the ring, as the caller says.
            unsafe { self.desc.add(idx).write_volatile(TxDesc::empty()) };
        }
        fence(Ordering::Release);
    }

    /// Where the card has to stop.
    pub fn tail(&self) -> usize {
        self.tail
    }

    /// `false`: the ring is full.
    pub fn add(&mut self, buffer: u16, addr: u64, length: u16) -> bool {
        let next = (self.tail + 1) % TX_RING_SIZE;
        if self.desc.is_null() || next == self.first {
            return false;
        }
        let desc = TxDesc { addr, length, cmd: TX_CMD_EOP | TX_CMD_IFCS | TX_CMD_RS, status: 0, ..TxDesc::empty() };
        // SAFETY: inside the ring, and the card does not have this place.
        unsafe { self.desc.add(self.tail).write_volatile(desc) };
        // Before the card is told.
        fence(Ordering::Release);
        self.buffers[self.tail] = buffer;
        self.tail = next;
        true
    }

    /// The next buffer whose packet has left.
    pub fn sent(&mut self) -> Option<u16> {
        while self.first != self.tail {
            // SAFETY: inside the ring.
            let status = unsafe { (&raw const (*self.desc.add(self.first)).status).read_volatile() };
            if status & DESC_STATUS_DD == 0 {
                return None;
            }
            fence(Ordering::Acquire);
            let buffer = core::mem::replace(&mut self.buffers[self.first], NONE);
            self.first = (self.first + 1) % TX_RING_SIZE;
            if buffer != NONE {
                return Some(buffer);
            }
        }
        None
    }

    /// The buffers of the packets that the card still has go back to nobody.
    pub fn forget(&mut self) {
        self.buffers = [NONE; TX_RING_SIZE];
    }
}
