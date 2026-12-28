//! A device that goes wrong, on purpose: `edu` of QEMU copies between its own memory and any address that
//! it is told. It stands for a disk or a USB controller whose firmware is hostile, and shows what the
//! hardware IOMMU really stops. Only in kernels built with `phoenix-fault-injection`.

use crate::arch::x86_64::cpu::tsc;
use crate::arch::x86_64::memory_iface::KERNEL_FAULT_ALLOC;
use super::confine;
use crate::exophoenix::stage0;
use crate::exophoenix::stage0::hardware_scan::{pci_read_dword, pci_write_dword};
use crate::memory::core::{fixmap_slot_addr, phys_to_virt, Frame, PageFlags, PhysAddr, FIXMAP_EDU_MMIO};
use crate::memory::dma::iommu::intel_vtd::{VtdHardwareFault, INTEL_VTD};
use crate::memory::dma::iommu::PciBdf;
use crate::memory::virt::address_space::kernel::KERNEL_AS;
use crate::memory::virt::address_space::tlb;

const VENDOR_AND_DEVICE: (u16, u16) = (0x1234, 0x11E8);
const PAGE: usize = 4096;
/// Bytes of each copy, and where they are in the memory of the device.
const SIZE: usize = 64;
const BUFFER: u64 = 0x40000;

pub struct RogueDevice {
    registers: u64,
    bdf: PciBdf,
}

/// Memory seen by the processor, whoever it belongs to.
fn snapshot(phys: u64) -> [u8; SIZE] {
    // SAFETY: every caller gives RAM, that the physmap covers.
    core::array::from_fn(|i| unsafe { ((phys_to_virt(PhysAddr::new(phys)).as_u64() + i as u64) as *const u8).read_volatile() })
}

fn fill(phys: u64, value: u8) {
    // SAFETY: a page that the caller has just allocated.
    unsafe { core::ptr::write_bytes(phys_to_virt(PhysAddr::new(phys)).as_u64() as *mut u8, value, PAGE) }
}

impl RogueDevice {
    pub fn find() -> Option<Self> {
        let is_it = |device: &stage0::hardware_scan::PciDeviceRecord| (device.vendor_id, device.device_id) == VENDOR_AND_DEVICE;
        let device = (0..stage0::b_device_count()).filter_map(stage0::b_device).find(is_it)?;
        let bdf = PciBdf::new(device.bus, device.device, device.function);
        let config = |offset| pci_read_dword(bdf.bus, bdf.dev, bdf.func, offset);
        let bar = config(0x10);
        let registers = u64::from(bar & !0xF) | if bar & 6 == 4 { u64::from(config(0x14)) << 32 } else { 0 };
        if bar & 1 != 0 || registers == 0 {
            return None;
        }
        let answers = 1 << 1;
        pci_write_dword(bdf.bus, bdf.dev, bdf.func, 0x04, config(0x04) | answers);
        let page = fixmap_slot_addr(FIXMAP_EDU_MMIO);
        if KERNEL_AS.translate(page).is_none() {
            let flags = PageFlags::PRESENT | PageFlags::WRITABLE | PageFlags::NO_EXECUTE | PageFlags::NO_CACHE | PageFlags::GLOBAL;
            let frame = Frame::containing(PhysAddr::new(registers));
            // SAFETY: the registers of the device, in a slot that is kept for them.
            unsafe {
                KERNEL_AS.map(page, frame, flags, &KERNEL_FAULT_ALLOC).ok()?;
                tlb::flush_single(page);
            }
        }
        let found = Self { registers: page.as_u64() + (registers & 0xFFF), bdf };
        (found.read(0) & 0xFF == 0xED).then_some(found)
    }

    fn read(&self, offset: u64) -> u64 {
        // SAFETY: its registers, mapped by `find`.
        unsafe { ((self.registers + offset) as *const u32).read_volatile() }.into()
    }

    fn write(&self, offset: u64, value: u64) {
        // SAFETY: as above.
        unsafe { ((self.registers + offset) as *mut u64).write_volatile(value) }
    }

    /// Copies `SIZE` bytes from its memory to `phys`, or the other way. What the IOMMU has said of it.
    fn copy(&self, to_ram: bool, phys: u64) -> Option<VtdHardwareFault> {
        const SOURCE: u64 = 0x80;
        const TARGET: u64 = 0x88;
        const COUNT: u64 = 0x90;
        const COMMAND: u64 = 0x98;
        const RUN: u64 = 1;
        const TO_RAM: u64 = 2;
        // Its driver, as hostile as itself, lets it start transfers. The kernel had stopped it.
        let starts_transfers = 1 << 2;
        let state = pci_read_dword(self.bdf.bus, self.bdf.dev, self.bdf.func, 0x04);
        pci_write_dword(self.bdf.bus, self.bdf.dev, self.bdf.func, 0x04, state | starts_transfers);
        INTEL_VTD.clear_all_hardware_faults();
        let (source, target) = if to_ram { (BUFFER, phys) } else { (phys, BUFFER) };
        self.write(SOURCE, source);
        self.write(TARGET, target);
        self.write(COUNT, SIZE as u64);
        self.write(COMMAND, RUN | if to_ram { TO_RAM } else { 0 });
        // It starts after 100 ms.
        let (start, limit) = (tsc::read_tsc(), tsc::tsc_ms_to_cycles(1500).max(1));
        while self.read(COMMAND) & RUN != 0 && tsc::read_tsc().wrapping_sub(start) < limit {
            // This wait has an end: it is not taken for a processor that is stuck.
            crate::exophoenix::stall_watch::still_working();
            core::hint::spin_loop();
        }
        INTEL_VTD.poll_hardware_dmar_fault().filter(|fault| fault.source_id == self.bdf.as_u16() && fault.fault_addr == phys)
    }

    /// Without a driver, it writes on the kernel. The fault, if the hardware stopped it.
    pub fn attacks_the_kernel(&self) -> Option<VtdHardwareFault> {
        const KERNEL: u64 = 0x10_0000;
        let before = snapshot(KERNEL);
        self.copy(true, KERNEL).filter(|_| snapshot(KERNEL) == before)
    }

    /// With a driver that gives it one page: it reaches this page, for as long as it is given, and no other.
    pub fn stays_in_its_cage(&self) -> Result<(), &'static str> {
        let page = |count| crate::fs::exofs_hal::virtio_adapter::kernel_dma_alloc(count).map(|(phys, _)| phys as u64).ok_or("no memory");
        // Its page is the first of two.
        let (given, other) = (page(2)?, page(1)?);
        fill(given, 0x5A);
        fill(given + PAGE as u64, 0xA5);
        fill(other, 0xA5);
        let domain = confine::confine_for_kernel(self.bdf).map_err(|_| "no domain")?;
        let result = self.tries_everything(domain, given, other);
        confine::cut(self.bdf);
        result?;
        if self.copy(true, given).is_none() || snapshot(given) != [0xC3; SIZE] {
            return Err("without a driver any more, it still writes");
        }
        Ok(())
    }

    fn tries_everything(
        &self,
        domain: crate::memory::dma::core::types::IommuDomainId,
        given: u64,
        other: u64,
    ) -> Result<(), &'static str> {
        if self.copy(false, given).is_none() {
            return Err("it reads a page before it is given");
        }
        confine::allow(domain, given, 1).map_err(|_| "the page cannot be given")?;
        if self.copy(false, given).is_some() {
            return Err("it cannot read its page");
        }
        // Its memory now holds 0x5A. The page next to its own, and the page of somebody else.
        for phys in [other, given + PAGE as u64] {
            if self.copy(true, phys).is_none() || snapshot(phys) != [0xA5; SIZE] {
                return Err("it writes outside of its page");
            }
        }
        // The refused copy has emptied its memory, or left what was there: never what it asked for.
        if self.copy(false, other).is_none() || self.copy(true, given).is_some() || snapshot(given) == [0xA5; SIZE] {
            return Err("it reads outside of its page");
        }
        fill(given, 0x5A);
        self.copy(false, given);
        fill(given, 0);
        if self.copy(true, given).is_some() || snapshot(given) != [0x5A; SIZE] {
            return Err("it cannot write to its page");
        }
        confine::forbid(domain, given).map_err(|_| "the page cannot be taken back")?;
        fill(given, 0xC3);
        if self.copy(true, given).is_none() || snapshot(given) != [0xC3; SIZE] {
            return Err("it writes to a page that was taken back");
        }
        Ok(())
    }
}
