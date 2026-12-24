//! What the controller driver needs from the machine.

use core::sync::atomic::{fence, Ordering};

pub const PAGE: usize = 4096;

pub trait Hw {
    /// Size of the register window.
    fn size(&self) -> usize;
    fn read32(&self, offset: usize) -> u32;
    fn write32(&mut self, offset: usize, value: u32);
    /// The controller may reach memory from now on: it has been reset.
    fn start_dma(&mut self) -> bool;
    /// Zeroed pages, contiguous for the device. Never given back.
    fn dma(&mut self, pages: usize) -> Option<Dma>;
    fn now_ms(&self) -> u64;
    fn pause_ms(&self, ms: u64);
}

/// Memory shared with the controller. Every access is checked.
#[derive(Clone, Copy)]
pub struct Dma {
    bus: u64,
    memory: *mut u8,
    size: usize,
}

impl Dma {
    /// # Safety
    /// `memory` is valid for `size` bytes for ever, only used through this value and its copies,
    /// aligned on a page, and the device sees it at `bus`.
    pub const unsafe fn new(bus: u64, memory: *mut u8, size: usize) -> Self {
        Self { bus, memory, size }
    }

    pub fn bus(&self) -> u64 {
        self.bus
    }

    /// `pages` pages from the page `first`.
    pub fn pages(&self, first: usize, pages: usize) -> Self {
        let offset = first * PAGE;
        assert!(offset + pages * PAGE <= self.size);
        // SAFETY: inside this area (checked above).
        Self { bus: self.bus + offset as u64, memory: unsafe { self.memory.add(offset) }, size: pages * PAGE }
    }

    pub fn read32(&self, offset: usize) -> u32 {
        assert!(offset % 4 == 0 && offset + 4 <= self.size);
        // SAFETY: inside the area and aligned (checked above).
        unsafe { self.memory.add(offset).cast::<u32>().read_volatile() }
    }

    pub fn write32(&self, offset: usize, value: u32) {
        assert!(offset % 4 == 0 && offset + 4 <= self.size);
        // SAFETY: as in `read32`.
        unsafe { self.memory.add(offset).cast::<u32>().write_volatile(value) }
    }

    pub fn write64(&self, offset: usize, value: u64) {
        self.write32(offset, value as u32);
        self.write32(offset + 4, (value >> 32) as u32);
    }

    pub fn clear(&self) {
        // SAFETY: the whole area.
        unsafe { self.memory.write_bytes(0, self.size) };
        fence(Ordering::SeqCst);
    }

    pub fn copy_in(&self, offset: usize, data: &[u8]) {
        assert!(offset + data.len() <= self.size);
        // SAFETY: inside the area (checked above); `data` is ordinary memory.
        unsafe { self.memory.add(offset).copy_from_nonoverlapping(data.as_ptr(), data.len()) };
        fence(Ordering::SeqCst);
    }

    pub fn copy_out(&self, offset: usize, out: &mut [u8]) {
        assert!(offset + out.len() <= self.size);
        fence(Ordering::SeqCst);
        // SAFETY: inside the area (checked above); `out` is ordinary memory.
        unsafe { self.memory.add(offset).copy_to_nonoverlapping(out.as_mut_ptr(), out.len()) }
    }
}
