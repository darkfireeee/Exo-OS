//! What the disk adapters of ExoFS (`fs/exofs_hal`) need from the machine: registers, DMA
//! pages, time.
//!
//! The controllers are written against [`DiskHal`], so that host tests can put a hostile
//! controller in front of them.

use crate::fs::exofs::core::{ExofsError, ExofsResult};
use alloc::vec::Vec;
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

    fn copy_to(&self, out: &mut [u8]) {
        // SAFETY: never past the end of either side, and they are distinct.
        unsafe { self.virt.as_ptr().copy_to_nonoverlapping(out.as_mut_ptr(), out.len().min(BLOCK)) }
    }

    fn copy_from(&self, data: &[u8]) {
        // SAFETY: never past the end of either side, and they are distinct.
        unsafe { self.virt.as_ptr().copy_from_nonoverlapping(data.as_ptr(), data.len().min(BLOCK)) }
    }
}

/// The pages that the bytes of a request go through. They are there from the start: a request never waits for memory.
pub struct Buffer(Vec<DmaPage>);

impl Buffer {
    /// Blocks of the largest request: 256 KiB.
    pub const MOST: usize = 64;

    /// As many pages as there are, one at least.
    pub fn new<H: DiskHal>(hal: &H) -> Option<Self> {
        let mut pages = Vec::new();
        pages.try_reserve_exact(Self::MOST).ok()?;
        pages.extend(core::iter::from_fn(|| hal.dma_page()).take(Self::MOST));
        (!pages.is_empty()).then_some(Self(pages))
    }

    pub fn blocks(&self) -> usize {
        self.0.len()
    }

    /// The first one also has the answers of a disk about itself.
    pub fn first(&self) -> &DmaPage {
        &self.0[0]
    }

    pub fn pages(&self, count: usize) -> &[DmaPage] {
        &self.0[..count]
    }

    /// Called only while no command is in flight.
    pub fn copy_to(&self, out: &mut [u8]) {
        out.chunks_mut(BLOCK).zip(&self.0).for_each(|(part, page)| page.copy_to(part));
    }

    /// Called only while no command is in flight.
    pub fn copy_from(&self, data: &[u8]) {
        data.chunks(BLOCK).zip(&self.0).for_each(|(part, page)| page.copy_from(part));
    }
}

/// The parts of a request that a buffer can hold: the first block and the bytes of each one. An error if it is not of whole
/// blocks.
pub fn parts(lba: u64, bytes: usize, buffer: usize) -> ExofsResult<impl Iterator<Item = (u64, core::ops::Range<usize>)>> {
    if bytes == 0 || !bytes.is_multiple_of(BLOCK) {
        return Err(ExofsError::InvalidSize);
    }
    let size = buffer * BLOCK;
    Ok((0..bytes).step_by(size).map(move |at| (lba.saturating_add((at / BLOCK) as u64), at..bytes.min(at + size))))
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

/// For who asks for one block, and only one.
pub fn is_one_block(buf: &[u8]) -> ExofsResult<()> {
    if buf.len() == BLOCK { Ok(()) } else { Err(ExofsError::InvalidSize) }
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
