//! What the disk adapters of ExoFS (`fs/exofs_hal`) need from the machine: registers, DMA
//! pages, time.
//!
//! The controllers are written against [`DiskHal`], so that host tests can put a hostile
//! controller in front of them.

use crate::fs::exofs::core::{ExofsError, ExofsResult};
use core::ptr::NonNull;

/// Block given to ExoFS, and size of the DMA pages.
pub const BLOCK: usize = 4096;

/// A zeroed 4 KiB page the device can write to. Never given back while a controller may use it.
pub struct DmaPage {
    phys: u64,
    virt: NonNull<u8>,
}

// SAFETY: the page belongs to its `DmaPage`; only the device shares it, through volatile accesses.
unsafe impl Send for DmaPage {}

impl DmaPage {
    /// # Safety
    /// `virt` must map `BLOCK` writable bytes at the bus address `phys`, owned by the caller.
    pub unsafe fn new(phys: u64, virt: NonNull<u8>) -> Self {
        Self { phys, virt }
    }

    pub fn phys(&self) -> u64 {
        self.phys
    }

    pub fn read32(&self, offset: usize) -> u32 {
        assert!(offset.is_multiple_of(4) && offset + 4 <= BLOCK);
        // SAFETY: in bounds and aligned (checked above); the page is mapped as long as `self`.
        u32::from_le(unsafe { self.virt.as_ptr().add(offset).cast::<u32>().read_volatile() })
    }

    pub fn write32(&self, offset: usize, value: u32) {
        assert!(offset.is_multiple_of(4) && offset + 4 <= BLOCK);
        // SAFETY: as in `read32`.
        unsafe { self.virt.as_ptr().add(offset).cast::<u32>().write_volatile(value.to_le()) }
    }

    pub fn read64(&self, offset: usize) -> u64 {
        u64::from(self.read32(offset)) | u64::from(self.read32(offset + 4)) << 32
    }

    pub fn write64(&self, offset: usize, value: u64) {
        self.write32(offset, value as u32);
        self.write32(offset + 4, (value >> 32) as u32);
    }

    pub fn clear(&self) {
        // SAFETY: the page is `BLOCK` bytes long.
        unsafe { self.virt.as_ptr().write_bytes(0, BLOCK) }
    }

    /// Called only while no command is in flight.
    pub fn copy_to(&self, out: &mut [u8; BLOCK]) {
        // SAFETY: both sides are `BLOCK` bytes long and distinct.
        unsafe { self.virt.as_ptr().copy_to_nonoverlapping(out.as_mut_ptr(), BLOCK) }
    }

    /// Called only while no command is in flight.
    pub fn copy_from(&self, data: &[u8; BLOCK]) {
        // SAFETY: both sides are `BLOCK` bytes long and distinct.
        unsafe { self.virt.as_ptr().copy_from_nonoverlapping(data.as_ptr(), BLOCK) }
    }
}

pub trait DiskHal: Send {
    fn read32(&self, offset: usize) -> u32;
    fn write32(&self, offset: usize, value: u32);
    /// Size of the register window.
    fn window(&self) -> usize;
    fn dma_page(&self) -> Option<DmaPage>;
    /// Lets the controller reach memory. To be called once it is stopped: the firmware may have left it at
    /// work, on memory that it does not have any more.
    fn start_dma(&self);
    fn now_ns(&self) -> u64;
}

/// Waits until `done` returns true, for at most `limit_ns`.
pub fn wait_until<H: DiskHal>(hal: &H, limit_ns: u64, mut done: impl FnMut() -> bool) -> bool {
    /// Bound if the clock does not run.
    const MAX_SPINS: u32 = 200_000_000;
    let start = hal.now_ns();
    let mut spins = 0u32;
    loop {
        if done() {
            return true;
        }
        spins = spins.saturating_add(1);
        if hal.now_ns().saturating_sub(start) > limit_ns || spins > MAX_SPINS {
            // The task may have been stopped between the last look and the clock.
            return done();
        }
        core::hint::spin_loop();
    }
}

pub fn block_of(buf: &mut [u8]) -> ExofsResult<&mut [u8; BLOCK]> {
    buf.try_into().map_err(|_| ExofsError::InvalidSize)
}

pub const MS: u64 = 1_000_000;

#[cfg(target_os = "none")]
pub use machine::{controllers, leave, KernelHal};

#[cfg(target_os = "none")]
mod machine {
    use super::{DiskHal, DmaPage};
    use crate::drivers::iommu::confine;
    use crate::drivers::PciDeviceInfo;
    use crate::fs::exofs_hal::virtio_adapter::{kernel_dma_alloc, kernel_mmio_phys_to_virt};
    use crate::memory::dma::core::types::IommuDomainId;
    use crate::memory::dma::iommu::PciBdf;
    use core::ptr::NonNull;

    /// Registers of a PCI function, mapped uncached for good. The device reaches its DMA pages, and no
    /// other memory.
    pub struct KernelHal {
        base: NonNull<u8>,
        size: usize,
        domain: IommuDomainId,
        device: PciDeviceInfo,
    }

    // SAFETY: device registers, used by one owner at a time (the adapter's lock).
    unsafe impl Send for KernelHal {}

    impl KernelHal {
        pub fn map(device: &PciDeviceInfo, bar: usize, min_size: usize) -> Option<Self> {
            /// Enough for the doorbells of NVMe and for the 32 ports of AHCI.
            const MAX_WINDOW: u64 = 64 * 1024;
            let bar = device.bars.get(bar)?;
            let size = bar.size.min(MAX_WINDOW) as usize;
            if bar.kind != 0 || bar.phys == 0 || size < min_size {
                return None;
            }
            // SAFETY: a memory BAR reported by the function itself, of at least `size` bytes.
            let base = unsafe { kernel_mmio_phys_to_virt(bar.phys as usize, size) }?;
            let domain = confine::confine_for_kernel(bdf_of(device)).ok()?;
            crate::drivers::open_registers(device);
            Some(Self { base, size, domain, device: *device })
        }
    }

    fn bdf_of(device: &PciDeviceInfo) -> PciBdf {
        PciBdf::new(device.bus, device.device, device.function)
    }

    /// The kernel does not use this controller: it can neither read nor write memory any more.
    pub fn leave(device: &PciDeviceInfo) {
        crate::drivers::set_kernel_device_active(device, false);
        confine::cut(bdf_of(device));
    }

    impl DiskHal for KernelHal {
        fn read32(&self, offset: usize) -> u32 {
            assert!(offset.is_multiple_of(4) && offset + 4 <= self.size);
            // SAFETY: in the mapped window, aligned (checked above).
            unsafe { self.base.as_ptr().add(offset).cast::<u32>().read_volatile() }
        }

        fn write32(&self, offset: usize, value: u32) {
            assert!(offset.is_multiple_of(4) && offset + 4 <= self.size);
            // SAFETY: as in `read32`.
            unsafe { self.base.as_ptr().add(offset).cast::<u32>().write_volatile(value) }
        }

        fn window(&self) -> usize {
            self.size
        }

        fn dma_page(&self) -> Option<DmaPage> {
            let (phys, virt) = kernel_dma_alloc(1)?;
            confine::allow(self.domain, phys as u64, 1).ok()?;
            // SAFETY: a zeroed page of the DMA allocator, below 4 GiB, never given back.
            Some(unsafe { DmaPage::new(phys as u64, virt) })
        }

        fn start_dma(&self) {
            crate::drivers::set_kernel_device_active(&self.device, true);
        }

        fn now_ns(&self) -> u64 {
            crate::arch::x86_64::time::ktime::ktime_get_ns()
        }
    }

    /// PCI functions of a storage class.
    pub fn controllers(subclass: u8, prog_if: u8) -> impl Iterator<Item = PciDeviceInfo> {
        const MASS_STORAGE: u16 = 1;
        (0..16)
            .map_while(move |i| crate::drivers::find_pci_device(0, 0, MASS_STORAGE, subclass.into(), i))
            .filter(move |device| device.prog_if == prog_if)
    }
}
