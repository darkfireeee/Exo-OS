//! exo-storage-common-hal — Concrete HAL trait implementation for Exo-OS userspace
//!
//! Provides the hardware primitives required for Ring 3 execution of storage
//! drivers (AHCI, NVMe, VirtIO-Blk) in compliance with the formal TLA+ invariants:
//! - S19/S20: Atomic BDF/MMIO claim (`SYS_PCI_CLAIM`).
//! - S24: PCI topology registration before IRQ (`SYS_PCI_SET_TOPOLOGY`).
//! - S39/S40: Contiguous DMA allocation pinned in IOMMU domains (`SYS_DMA_ALLOC`/`SYS_DMA_FREE`).
//! - S31: Synchronous FLUSH acknowledgment before VFS tree updates.
//! - SRV-02: Strict #![no_std], pure integer arithmetic.

#![no_std]

pub mod block_ipc;

use exo_syscall_abi as syscall;
pub use block_ipc::{BlockCmdWire, BlockDeviceOps, BlockIpcReply, BlockIpcRequest, BlockReplyWire, run_block_server};

/// Hardware abstraction for userspace storage drivers
#[derive(Clone, Copy, Debug)]
pub struct ExoUserspaceStorageHal {
    pub mmio_base: *mut u8,
    pub mmio_size: usize,
    pub bar_phys: u64,
    pub bdf: u32,
}

unsafe impl Send for ExoUserspaceStorageHal {}
unsafe impl Sync for ExoUserspaceStorageHal {}

impl ExoUserspaceStorageHal {
    pub const fn empty() -> Self {
        Self {
            mmio_base: core::ptr::null_mut(),
            mmio_size: 0,
            bar_phys: 0,
            bdf: 0,
        }
    }

    /// Claims and maps the PCI resources required by the controller
    pub fn claim_and_map_pci(bar_phys: u64, bar_size: u64, bdf: u32) -> Result<Self, i64> {
        let pid = unsafe { syscall::syscall0(syscall::SYS_GETPID) };
        if pid <= 0 {
            return Err(syscall::EACCES);
        }

        // 1. Atomic BDF / MMIO claim (TLA+ S19, S20)
        let claim = unsafe {
            syscall::syscall5(
                syscall::SYS_PCI_CLAIM,
                bar_phys,
                bar_size,
                pid as u64,
                bdf as u64,
                1,
            )
        };
        if claim < 0 {
            return Err(claim);
        }

        // 2. Map MMIO into user virtual address space
        let mapped = unsafe { syscall::syscall2(syscall::SYS_MMIO_MAP, bar_phys, bar_size) };
        if mapped < 0 {
            return Err(mapped);
        }

        // 3. Enable PCI Bus Master
        let bm = unsafe { syscall::syscall1(syscall::SYS_PCI_BUS_MASTER, 1) };
        if bm < 0 {
            return Err(bm);
        }

        // 4. TLA+ S24 invariant: Set topology before any IRQ registration
        let topo = unsafe {
            syscall::syscall3(
                syscall::SYS_PCI_SET_TOPOLOGY,
                bdf as u64,
                0, // Direct root bridge
                1, // has_parent
            )
        };
        if topo < 0 {
            return Err(topo);
        }

        Ok(Self {
            mmio_base: mapped as u64 as *mut u8,
            mmio_size: bar_size as usize,
            bar_phys,
            bdf,
        })
    }

    /// Contiguous DMA allocation via SYS_DMA_ALLOC syscall (TLA+ S39/S40)
    pub fn dma_alloc(&self, pages: usize) -> Option<(u64, *mut u8)> {
        let size = pages.checked_mul(4096)?;
        let mut virt: u64 = 0;
        let iova = unsafe {
            syscall::syscall6(
                syscall::SYS_DMA_ALLOC,
                size as u64,
                syscall::DMA_BOTH_WAYS,
                &mut virt as *mut u64 as u64,
                0,
                0,
                0,
            )
        };
        if iova > 0 && virt != 0 {
            Some((iova as u64, virt as *mut u8))
        } else {
            None
        }
    }

    /// Contiguous DMA deallocation via SYS_DMA_FREE syscall
    ///
    /// # Safety
    /// The caller must ensure that `phys` corresponds to a valid DMA allocation of `pages` pages
    /// and that no device is still accessing this region.
    pub unsafe fn dma_dealloc(&self, phys: u64, pages: usize) {
        if let Some(size) = pages.checked_mul(4096) {
            let _ = syscall::syscall6(
                syscall::SYS_DMA_FREE,
                phys,
                size as u64,
                0,
                0,
                0,
                0,
            );
        }
    }

    #[inline]
    pub fn mmio_read32(&self, off: usize) -> u32 {
        if off + 4 <= self.mmio_size && !self.mmio_base.is_null() {
            unsafe { core::ptr::read_volatile(self.mmio_base.add(off) as *const u32) }
        } else {
            0
        }
    }

    #[inline]
    pub fn mmio_write32(&self, off: usize, val: u32) {
        if off + 4 <= self.mmio_size && !self.mmio_base.is_null() {
            unsafe { core::ptr::write_volatile(self.mmio_base.add(off) as *mut u32, val) }
        }
    }

    #[inline]
    pub fn mmio_read64(&self, off: usize) -> u64 {
        if off + 8 <= self.mmio_size && !self.mmio_base.is_null() {
            unsafe { core::ptr::read_volatile(self.mmio_base.add(off) as *const u64) }
        } else {
            0
        }
    }

    #[inline]
    pub fn mmio_write64(&self, off: usize, val: u64) {
        if off + 8 <= self.mmio_size && !self.mmio_base.is_null() {
            unsafe { core::ptr::write_volatile(self.mmio_base.add(off) as *mut u64, val) }
        }
    }
}
