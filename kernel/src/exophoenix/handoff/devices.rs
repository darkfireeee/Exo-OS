//! Devices are cut from the memory, and their messages are masked.

use core::sync::atomic::Ordering;

use crate::exophoenix::stage0;
use crate::memory::dma::iommu::INTEL_VTD;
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
    }
}

pub(super) fn reset_irq_watchdogs_after_restore() {
    crate::arch::x86_64::time::ktime::phoenix_reset_time_base();
    crate::arch::x86_64::irq::routing::reset_all_masked_since();
}
