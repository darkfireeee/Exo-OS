// kernel/src/memory/swap/backend.rs
//
// Swap backend — manages swap devices (partition or file).
// Layer 0 — no dependencies towards fs/process/scheduler.
// Integration with the FS is done via the `SwapDevice` trait.

use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

use crate::memory::core::types::PhysAddr;

// ─────────────────────────────────────────────────────────────────────────────
// SWAP DEVICE ABSTRACTION TRAIT
// ─────────────────────────────────────────────────────────────────────────────

/// Swap slot identifier (index of a page in the swap).
#[derive(Copy, Clone, Eq, PartialEq, Ord, PartialOrd, Debug)]
#[repr(transparent)]
pub struct SwapSlot(pub u64);

impl SwapSlot {
    #[inline]
    pub fn as_u64(self) -> u64 {
        self.0
    }
}

/// Swap device abstraction trait.
/// Implemented by the FS/block layer subsystem, but defined here (Layer 0).
pub trait SwapDevice: Send + Sync {
    /// Reads a swap page from the device into physical memory `dst`.
    ///
    /// # Safety
    /// `dst` must be a valid physical frame.
    unsafe fn read_page(&self, slot: SwapSlot, dst: PhysAddr) -> Result<(), SwapError>;
}

// ─────────────────────────────────────────────────────────────────────────────
// SWAP ERRORS
// ─────────────────────────────────────────────────────────────────────────────

#[derive(Copy, Clone, Eq, PartialEq, Debug)]
#[repr(u8)]
pub enum SwapError {
    NoDevice = 0,
    NoSlot = 1,
    IoError = 2,
    InvalidSlot = 3,
    DeviceFull = 4,
    NotEnabled = 5,
    Corrupted = 6,
}

// ─────────────────────────────────────────────────────────────────────────────
// SWAP DEVICE REGISTRY
// ─────────────────────────────────────────────────────────────────────────────

pub const MAX_SWAP_DEVICES: usize = 8;

/// Table of registered swap devices.
pub struct SwapBackendRegistry {
    devices: [Option<&'static dyn SwapDevice>; MAX_SWAP_DEVICES],
    count: AtomicU32,
    enabled: AtomicBool,
    // Global statistics.
    pub stats_reads: AtomicU64,
    pub stats_writes: AtomicU64,
    pub stats_errors: AtomicU64,
    pub stats_slots_freed: AtomicU64,
}

// SAFETY: devices is protected by AtomicU32 (write-once per slot during init).
unsafe impl Sync for SwapBackendRegistry {}
unsafe impl Send for SwapBackendRegistry {}

impl SwapBackendRegistry {
    const fn new() -> Self {
        SwapBackendRegistry {
            devices: [None; MAX_SWAP_DEVICES],
            count: AtomicU32::new(0),
            enabled: AtomicBool::new(false),
            stats_reads: AtomicU64::new(0),
            stats_writes: AtomicU64::new(0),
            stats_errors: AtomicU64::new(0),
            stats_slots_freed: AtomicU64::new(0),
        }
    }

    /// Reads a page from swap.
    ///
    /// # Safety
    /// `dst` must be a valid physical frame.
    pub unsafe fn read_page(
        &self,
        dev_idx: usize,
        slot: SwapSlot,
        dst: PhysAddr,
    ) -> Result<(), SwapError> {
        if dev_idx >= MAX_SWAP_DEVICES {
            return Err(SwapError::InvalidSlot);
        }
        let dev = self.devices[dev_idx].ok_or(SwapError::NoDevice)?;
        let res = dev.read_page(slot, dst);
        match &res {
            Ok(_) => {
                self.stats_reads.fetch_add(1, Ordering::Relaxed);
            }
            Err(_) => {
                self.stats_errors.fetch_add(1, Ordering::Relaxed);
            }
        }
        res
    }
}

pub static SWAP_BACKEND: SwapBackendRegistry = SwapBackendRegistry::new();

// ─────────────────────────────────────────────────────────────────────────────
// SWAP ENTRY (in the page table)
// ─────────────────────────────────────────────────────────────────────────────

/// Encoding of a swap entry in the PTE (not present with swap info).
/// Format: bits [63:12] = slot, bits [11:9] = dev_idx, bit [0] = 0 (not present).
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
#[repr(transparent)]
pub struct SwapPte(pub u64);

impl SwapPte {
    pub const SWAP_FLAG: u64 = 0b10; // bit 1 = swap marker (bit 0 = 0 = not present)

    pub fn is_swap(raw: u64) -> bool {
        raw & 1 == 0 && raw & Self::SWAP_FLAG != 0
    }

    pub fn dev_idx(self) -> usize {
        ((self.0 >> 9) & 0x7) as usize
    }
    pub fn slot(self) -> SwapSlot {
        SwapSlot(self.0 >> 12)
    }
}
