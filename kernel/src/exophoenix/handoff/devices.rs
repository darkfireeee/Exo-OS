//! Devices are cut from the memory, and their messages are masked.

#[cfg(not(test))]
use core::fmt::Write as _;
use core::sync::atomic::Ordering;

use crate::exophoenix::stage0;
use crate::memory::dma::iommu::{AMD_IOMMU, INTEL_VTD};
#[cfg(not(test))]
use exo_phoenix_ssr::metrics::PHOENIX_FLAG_DEGRADED_FREEZE_TIMEOUT;
use super::IOMMU_DRAIN_CONFIRMED;

pub(super) fn stage_soft_revoke_iommu() {
    // Soft revoke: mark intention and invalidate existing DMA translations.
    IOMMU_DRAIN_CONFIRMED.store(false, Ordering::Release);
    let blocked_domain = stage0::blocked_domain_id();

    if INTEL_VTD.is_initialized() && INTEL_VTD.unit_count() > 0 {
        // SAFETY: CPL0, VT-d initialized.
        unsafe {
            INTEL_VTD.flush_iotlb_domain(blocked_domain as u16, 0);
            if let Some(nic_dom) = crate::security::exoseal::active_nic_domain_id() {
                INTEL_VTD.flush_iotlb_for_iommu_domain(nic_dom, 0);
            }
        }
    } else if AMD_IOMMU.is_initialized() && AMD_IOMMU.unit_count() > 0 {
        // SAFETY: CPL0, AMD-Vi initialized (FIX-19).
        unsafe {
            AMD_IOMMU.flush_domain_and_devtab(blocked_domain as u16);
        }
    }

    IOMMU_DRAIN_CONFIRMED.store(true, Ordering::Release);
}

pub(super) fn stage_hard_revoke_iommu(with_drain: bool) {
    if with_drain {
        let _ = IOMMU_DRAIN_CONFIRMED.load(Ordering::Acquire);
    }

    let blocked_domain = stage0::blocked_domain_id();

    if INTEL_VTD.is_initialized() && INTEL_VTD.unit_count() > 0 {
        // SAFETY: CPL0, FIX-19 global Context-Cache + IOTLB invalidation across all DRHDs.
        unsafe {
            INTEL_VTD.invalidate_context_and_iotlb_global();
            INTEL_VTD.flush_iotlb_domain(blocked_domain as u16, 0);
            if let Some(nic_dom) = crate::security::exoseal::active_nic_domain_id() {
                INTEL_VTD.flush_iotlb_for_iommu_domain(nic_dom, 0);
            }
        }
    } else if AMD_IOMMU.is_initialized() && AMD_IOMMU.unit_count() > 0 {
        // SAFETY: CPL0, AMD-Vi INVAL_IOMMU_PAGES + COMPLETION_WAIT (FIX-19).
        unsafe {
            AMD_IOMMU.flush_domain_and_devtab(blocked_domain as u16);
        }
    }
}

const PCI_CAP_ID_MSI: u8 = 0x05;
const PCI_CAP_ID_MSIX: u8 = 0x11;
const PCI_CFG_ADDR: u16 = 0xCF8;
const PCI_CFG_DATA: u16 = 0xCFC;

#[inline(always)]
unsafe fn pci_read_dword_handoff(bus: u8, dev: u8, func: u8, offset: u8) -> u32 {
    let addr = 0x8000_0000u32
        | ((bus as u32) << 16)
        | ((dev as u32) << 11)
        | ((func as u32) << 8)
        | ((offset & 0xFC) as u32);
    crate::arch::x86_64::outl(PCI_CFG_ADDR, addr);
    crate::arch::x86_64::inl(PCI_CFG_DATA)
}

#[inline(always)]
unsafe fn pci_write_word_handoff(bus: u8, dev: u8, func: u8, offset: u8, value: u16) {
    let aligned = offset & 0xFC;
    let shift = ((offset & 0x2) * 8) as u32;
    let addr = 0x8000_0000u32
        | ((bus as u32) << 16)
        | ((dev as u32) << 11)
        | ((func as u32) << 8)
        | (aligned as u32);
    crate::arch::x86_64::outl(PCI_CFG_ADDR, addr);
    let mut dword = crate::arch::x86_64::inl(PCI_CFG_DATA);
    dword &= !(0xFFFF << shift);
    dword |= (value as u32) << shift;
    crate::arch::x86_64::outl(PCI_CFG_ADDR, addr);
    crate::arch::x86_64::outl(PCI_CFG_DATA, dword);
}

unsafe fn find_pci_cap(bus: u8, dev: u8, func: u8, cap_id: u8) -> Option<u8> {
    let status = (pci_read_dword_handoff(bus, dev, func, 0x04) >> 16) as u16;
    if status & 0x10 == 0 {
        return None;
    }

    let mut ptr = (pci_read_dword_handoff(bus, dev, func, 0x34) & 0xFF) as u8;
    let mut walked = 0usize;
    while ptr >= 0x40 && walked < 48 {
        let cap = pci_read_dword_handoff(bus, dev, func, ptr);
        if (cap & 0xFF) as u8 == cap_id {
            return Some(ptr);
        }
        let next = ((cap >> 8) & 0xFF) as u8;
        if next == 0 || next == ptr {
            break;
        }
        ptr = next;
        walked += 1;
    }

    None
}

pub(super) fn mask_all_msi_msix() {
    for i in 0..stage0::b_device_count() {
        let Some(dev) = stage0::b_device(i) else {
            continue;
        };

        // SAFETY: PCI config space access in ring0 for Stage0 devices.
        unsafe {
            // MSI: bit0 of MSI Control
            if let Some(msi_cap) = find_pci_cap(dev.bus, dev.device, dev.function, PCI_CAP_ID_MSI) {
                let ctrl_offset = msi_cap + 2;
                let raw = pci_read_dword_handoff(dev.bus, dev.device, dev.function, msi_cap);
                let ctrl = ((raw >> 16) & 0xFFFF) as u16;
                pci_write_word_handoff(
                    dev.bus,
                    dev.device,
                    dev.function,
                    ctrl_offset,
                    ctrl & !0x0001,
                );
            }

            // MSI-X: bit14 Function Mask of MSI-X Control
            if let Some(msix_cap) = find_pci_cap(dev.bus, dev.device, dev.function, PCI_CAP_ID_MSIX)
            {
                let ctrl_offset = msix_cap + 2;
                let raw = pci_read_dword_handoff(dev.bus, dev.device, dev.function, msix_cap);
                let ctrl = ((raw >> 16) & 0xFFFF) as u16;
                pci_write_word_handoff(
                    dev.bus,
                    dev.device,
                    dev.function,
                    ctrl_offset,
                    ctrl | 0x4000,
                );
            }
        }
    }

    core::sync::atomic::fence(Ordering::SeqCst);
}

pub(super) fn reset_irq_watchdogs_after_restore() {
    crate::arch::x86_64::time::ktime::phoenix_reset_time_base();
    crate::arch::x86_64::irq::routing::reset_all_masked_since();
}
