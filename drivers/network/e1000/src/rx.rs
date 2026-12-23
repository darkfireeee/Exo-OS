use core::sync::atomic::{fence, Ordering};

use crate::regs::DESC_STATUS_DD;

pub const RX_RING_SIZE: usize = 256;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct RxDesc {
    pub addr: u64,
    pub length: u16,
    pub checksum: u16,
    pub status: u8,
    pub errors: u8,
    pub special: u16,
}

const _: () = assert!(core::mem::size_of::<RxDesc>() == 16);

impl RxDesc {
    pub const fn empty() -> Self {
        Self {
            addr: 0,
            length: 0,
            checksum: 0,
            status: 0,
            errors: 0,
            special: 0,
        }
    }
}

pub struct RxRing {
    pub desc: *mut RxDesc,
    pub iova: u64,
    pub virt: u64,
    pub head: usize,
    pub len: usize,
}

impl RxRing {
    pub const fn empty() -> Self {
        Self {
            desc: core::ptr::null_mut(),
            iova: 0,
            virt: 0,
            head: 0,
            len: RX_RING_SIZE,
        }
    }

    pub fn is_ready(&self) -> bool {
        !self.desc.is_null()
    }

    pub unsafe fn init(&mut self, virt: u64, iova: u64) {
        self.virt = virt;
        self.iova = iova;
        self.desc = virt as *mut RxDesc;
        self.head = 0;
        self.len = RX_RING_SIZE;
        let mut idx = 0usize;
        while idx < RX_RING_SIZE {
            // SAFETY: caller guarantees `virt` points to RX_RING_SIZE DMA descriptors.
            unsafe {
                core::ptr::write_volatile(self.desc.add(idx), RxDesc::empty());
            }
            idx += 1;
        }
        fence(Ordering::Release);
    }

    pub unsafe fn reset(&mut self, ring_len: usize) {
        if self.desc.is_null() {
            return;
        }
        self.head = 0;
        self.len = ring_len.clamp(8, RX_RING_SIZE);
        let mut idx = 0usize;
        while idx < RX_RING_SIZE {
            // SAFETY: `self.desc` covers RX_RING_SIZE descriptors allocated in `init`.
            unsafe {
                core::ptr::write_volatile(self.desc.add(idx), RxDesc::empty());
            }
            idx += 1;
        }
        fence(Ordering::Release);
    }

    pub unsafe fn set_buffer(&mut self, idx: usize, iova: u64) {
        if idx >= self.len || self.desc.is_null() {
            return;
        }
        let desc = RxDesc {
            addr: iova,
            length: 0,
            checksum: 0,
            status: 0,
            errors: 0,
            special: 0,
        };
        // SAFETY: `idx < self.len <= RX_RING_SIZE`; volatile write publishes descriptor to NIC DMA.
        unsafe {
            core::ptr::write_volatile(self.desc.add(idx), desc);
        }
        fence(Ordering::Release);
    }

    pub unsafe fn poll_one(&mut self) -> Option<(u16, u16)> {
        if self.desc.is_null() || self.len == 0 {
            return None;
        }
        let idx = self.head % self.len;
        // SAFETY: `idx < self.len <= RX_RING_SIZE`; volatile read observes hardware DD write-back.
        let desc_ptr = unsafe { self.desc.add(idx) };
        let status = unsafe { core::ptr::read_volatile(core::ptr::addr_of!((*desc_ptr).status)) };
        if status & DESC_STATUS_DD == 0 {
            return None;
        }
        fence(Ordering::Acquire);
        // SAFETY: `desc_ptr` is valid and hardware DMA write completed before DD was set.
        let len = unsafe { core::ptr::read_volatile(core::ptr::addr_of!((*desc_ptr).length)) };
        // SAFETY: clearing status byte via volatile write prevents re-polling the same slot.
        unsafe {
            core::ptr::write_volatile(core::ptr::addr_of_mut!((*desc_ptr).status), 0);
        }
        self.head = (idx + 1) % self.len;
        Some((idx as u16, len))
    }
}
