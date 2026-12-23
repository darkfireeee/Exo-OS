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

pub struct TxRing {
    pub desc: *mut TxDesc,
    pub iova: u64,
    pub virt: u64,
    pub tail: usize,
}

impl TxRing {
    pub const fn empty() -> Self {
        Self {
            desc: core::ptr::null_mut(),
            iova: 0,
            virt: 0,
            tail: 0,
        }
    }

    pub fn is_ready(&self) -> bool {
        !self.desc.is_null()
    }

    pub unsafe fn init(&mut self, virt: u64, iova: u64) {
        self.virt = virt;
        self.iova = iova;
        self.desc = virt as *mut TxDesc;
        self.tail = 0;
        let mut idx = 0usize;
        while idx < TX_RING_SIZE {
            // SAFETY: caller guarantees `virt` covers TX_RING_SIZE DMA descriptors.
            unsafe {
                core::ptr::write_volatile(self.desc.add(idx), TxDesc::empty());
            }
            idx += 1;
        }
        fence(Ordering::Release);
    }

    pub unsafe fn prepare(&mut self, addr: u64, len: u16) -> Option<usize> {
        if self.desc.is_null() {
            return None;
        }
        let idx = self.tail & (TX_RING_SIZE - 1);
        // SAFETY: `idx < TX_RING_SIZE`; volatile read checks hardware DD completion bit.
        let desc_ptr = unsafe { self.desc.add(idx) };
        let status = unsafe { core::ptr::read_volatile(core::ptr::addr_of!((*desc_ptr).status)) };
        if status & DESC_STATUS_DD == 0 {
            return None;
        }
        fence(Ordering::Acquire);
        let next_desc = TxDesc {
            addr,
            length: len,
            csum_offset: 0,
            cmd: TX_CMD_EOP | TX_CMD_IFCS | TX_CMD_RS,
            status: 0,
            csum_start: 0,
            special: 0,
        };
        // SAFETY: `desc_ptr` is valid; volatile write publishes TX descriptor prior to TDT doorbell.
        unsafe {
            core::ptr::write_volatile(desc_ptr, next_desc);
        }
        fence(Ordering::Release);
        self.tail = (self.tail + 1) & (TX_RING_SIZE - 1);
        Some(idx)
    }

    pub unsafe fn completed(&self, idx: usize) -> bool {
        if self.desc.is_null() || idx >= TX_RING_SIZE {
            return false;
        }
        // SAFETY: `idx < TX_RING_SIZE`; volatile read prevents compiler hoisting in spin-wait loop.
        let desc_ptr = unsafe { self.desc.add(idx) };
        let done = (unsafe { core::ptr::read_volatile(core::ptr::addr_of!((*desc_ptr).status)) }
            & DESC_STATUS_DD)
            != 0;
        if done {
            fence(Ordering::Acquire);
        }
        done
    }
}
