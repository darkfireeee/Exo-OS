//! # drivers/iommu/confine.rs — What each device may touch
//!
//! A device reaches the memory that its driver gives it, and no other. Without a driver, it reaches nothing.
//!
//! The device speaks with physical addresses: its own table only says which pages exist for it. A device
//! that does not go through the IOMMU (the paravirtual ones of some hypervisors) works the same.
//! Network cards share a domain of their own, with addresses of their own: see `security/exoseal.rs`.
//!
//! The one exception comes from the firmware: the memory that it still shares with a device (RMRR), such as
//! the picture of an integrated graphics card, stays open to that device alone.

use crate::memory::core::constants::PAGE_SIZE;
use crate::memory::core::types::PhysAddr;
use crate::memory::dma::core::mapping::IOVA_ALLOCATOR;
use crate::memory::dma::core::types::{DmaDirection, DmaError, DmaMapFlags, IommuDomainId, IovaAddr};
use crate::memory::dma::iommu::domain::{PciBdf, SLPT_MUTATION_LOCK};
use crate::memory::dma::iommu::intel_vtd::{is_rmrr_safe_for_device_slpt, vtd_clflush_if_incoherent, INTEL_VTD};
use crate::memory::dma::iommu::page_table::{
    iommu_free_tree_levels, iommu_map_levels, max_iova_exclusive_for_levels, BuddyIommuFrameAlloc, IommuFrameAlloc,
};
use crate::memory::dma::iommu::{DomainType, IOMMU_DOMAINS};
#[cfg(target_os = "none")]
use crate::drivers::device_claims::PciBdf as PciFunction;

/// A new domain, without any device nor memory.
pub fn new_domain() -> Result<IommuDomainId, DmaError> {
    let domain = IOMMU_DOMAINS.create_domain(DomainType::Confined, 0, 0)?;
    let _ = IOMMU_DOMAINS.with_domain(domain, |domain| domain.activate());
    Ok(domain)
}

/// The device starts no more accesses to memory: without this, one that is cut off would try again without
/// end. What it has started may still come.
pub(super) fn stop(device: PciBdf) {
    #[cfg(target_os = "none")]
    crate::drivers::pci_cfg::set_bus_master(PciFunction { bus: device.bus, dev: device.dev, func: device.func }, false);
    #[cfg(not(target_os = "none"))]
    let _ = device;
}

/// The firmware may have left the device at work: it stops, and what it did wrong until now is not held
/// against its next driver. The driver lets it start again once it has reset it.
pub fn silence(device: PciBdf) {
    #[cfg(target_os = "none")]
    {
        crate::drivers::pci_cfg::silence(PciFunction { bus: device.bus, dev: device.dev, func: device.func });
        super::fault_handler::process_iommu_faults();
    }
    #[cfg(not(target_os = "none"))]
    let _ = device;
}

/// From now on, `device` reaches what `domain` has, and nothing else. An error means that it reaches
/// nothing at all.
pub fn confine(device: PciBdf, domain: IommuDomainId) -> Result<(), DmaError> {
    if IOMMU_DOMAINS.with_domain(domain, |domain| domain.contains_device(device)) == Some(true) {
        return Ok(());
    }
    silence(device);
    if !INTEL_VTD.translation_enabled() {
        return IOMMU_DOMAINS.with_domain(domain, |domain| domain.attach_device(device)).unwrap_or(Err(DmaError::InvalidParams));
    }
    let root = domain_table(domain).ok_or(DmaError::OutOfMemory)?;
    let is_attached = |attached: Result<u16, DmaError>| attached.inspect_err(|_| cut(device)).map(drop);
    let before = IOMMU_DOMAINS.find_domain_for_bdf(device).filter(|&before| before != domain);
    map_firmware_memory(root, device);
    IOMMU_DOMAINS.with_domain(domain, |domain| domain.attach_device(device)).unwrap_or(Err(DmaError::InvalidParams))?;
    // SAFETY: the table was made for this domain, with the depth that the hardware asks for.
    is_attached(unsafe { INTEL_VTD.attach_device_translated(device.bus, device.dev, device.func, domain, root) })?;
    if let Some(before) = before {
        leave(device, before);
    }
    say(format_args!("{:02x}:{:02x}.{} only reaches the memory of its driver", device.bus, device.dev, device.func));
    Ok(())
}

/// To the journal: a release kernel has no `log`.
pub(super) fn say(what: core::fmt::Arguments) {
    #[cfg(target_os = "none")]
    crate::arch::x86_64::terminal::debug_write(alloc::format!("IOMMU: {what}\n").as_bytes());
    #[cfg(not(target_os = "none"))]
    let _ = what;
}

/// The domain of a device that the kernel drives itself.
pub fn confine_for_kernel(device: PciBdf) -> Result<IommuDomainId, DmaError> {
    let is_confined = |domain: &IommuDomainId| {
        IOMMU_DOMAINS.with_domain(*domain, |domain| domain.domain_type == DomainType::Confined).unwrap_or(false)
    };
    if let Some(domain) = IOMMU_DOMAINS.find_domain_for_bdf(device).filter(is_confined) {
        return Ok(domain);
    }
    let domain = new_domain()?;
    confine(device, domain).inspect_err(|_| destroy(domain))?;
    Ok(domain)
}

/// Gives `pages` pages from `phys` to the devices of `domain`.
pub fn allow(domain: IommuDomainId, phys: u64, pages: usize) -> Result<(), DmaError> {
    let (phys, size) = (PhysAddr::new(phys), pages * PAGE_SIZE);
    IOVA_ALLOCATOR.map(phys, size, DmaDirection::Bidirection, DmaMapFlags::NONE, domain).map(drop)
}

/// Takes back what [`allow`] gave from `phys`. Once it returns, no device can touch it.
pub fn forbid(domain: IommuDomainId, phys: u64) -> Result<(), DmaError> {
    IOVA_ALLOCATOR.unmap(IovaAddr::new(phys), domain)
}

/// `device` reaches nothing any more. To be called before its memory goes to somebody else.
pub fn cut(device: PciBdf) {
    if INTEL_VTD.is_initialized() {
        // SAFETY: ring 0; the entry of this device only.
        unsafe { INTEL_VTD.revoke_device_bdf(device.bus, (device.dev << 3) | device.func) };
    }
    if let Some(domain) = IOMMU_DOMAINS.find_domain_for_bdf(device) {
        leave(device, domain);
    }
}

/// `device` is not in `domain` any more, which ends if it was made for it alone.
fn leave(device: PciBdf, domain: IommuDomainId) {
    let is_over = IOMMU_DOMAINS.with_domain(domain, |domain| {
        domain.detach_device(device);
        domain.domain_type == DomainType::Confined && domain.device_count.load(core::sync::atomic::Ordering::Relaxed) == 0
    });
    // That of a program ends with the program: see `pid_domain_registry.rs`.
    if is_over == Some(true) && super::pid_of_domain(domain).is_none() {
        destroy(domain);
    }
}

/// Ends a domain that no device is in, and frees its table.
pub fn destroy(domain: IommuDomainId) {
    let root = IOMMU_DOMAINS.with_domain(domain, |domain| {
        domain.deactivate();
        domain.page_table_phys().filter(|_| domain.domain_type == DomainType::Confined)
    });
    if !IOMMU_DOMAINS.destroy_domain(domain) {
        return;
    }
    if let Some(Some(root)) = root {
        // SAFETY: ring 0. The hardware must forget the table before its pages serve again.
        unsafe { INTEL_VTD.invalidate_context_and_iotlb_global() };
        let _guard = SLPT_MUTATION_LOCK.lock();
        // SAFETY: no domain and no device has this table any more.
        unsafe { iommu_free_tree_levels(root, INTEL_VTD.slpt_levels(), &mut BuddyIommuFrameAlloc) };
    }
}

/// Opens to each device what the firmware shares with it, before anything drives it. Network cards have
/// theirs with their domain.
pub fn confine_what_the_firmware_uses() {
    use crate::exophoenix::stage0;
    if !INTEL_VTD.translation_enabled() {
        return;
    }
    for device in (0..stage0::b_device_count()).filter_map(stage0::b_device) {
        let bdf = PciBdf::new(device.bus, device.device, device.function);
        let is_network = crate::memory::dma::iommu::is_pci_network_device(device.vendor_id, device.device_id, device.class_code);
        let shares = INTEL_VTD.matching_rmrrs_for_bdf(0, bdf.bus, bdf.dev, bdf.func).1 != 0;
        if shares && !is_network && confine_for_kernel(bdf).is_err() {
            say(format_args!("{:02x}:{:02x}.{} has lost what the firmware shares with it", bdf.bus, bdf.dev, bdf.func));
        }
    }
}

/// The table of a domain, made if it has none yet.
pub fn domain_table(domain_id: IommuDomainId) -> Option<PhysAddr> {
    if let Some(Some(existing)) = IOMMU_DOMAINS.with_domain(domain_id, |d| d.page_table_phys()) {
        return Some(existing);
    }

    let mut alloc = BuddyIommuFrameAlloc;
    let root_phys = alloc.alloc_table()?;
    let root_virt = crate::memory::core::address::phys_to_virt(root_phys);
    vtd_clflush_if_incoherent(root_virt.as_u64() as *const u8, PAGE_SIZE);

    let installed = IOMMU_DOMAINS.with_domain_mut(domain_id, |dom| {
        if let Some(existing) = dom.page_table_phys() {
            return existing;
        }
        // SAFETY: `root_phys` is a freshly allocated, zeroed, 4 KiB-aligned SLPT frame.
        unsafe {
            dom.set_page_table(root_phys);
        }
        root_phys
    });

    if installed != Some(root_phys) {
        alloc.free_table(root_phys);
    }
    installed
}

/// Identity-maps validated ACPI `RMRR` ranges matching `device` into `slpt_root`
/// per Intel VT-d Spec §8.4, rejecting any firmware range overlapping Kernel A, SSR, or Pool R3.
/// Returns the number of pages.
pub fn map_firmware_memory(slpt_root: PhysAddr, device: PciBdf) -> u64 {
    let levels = INTEL_VTD.slpt_levels();
    let Some(max_iova) = max_iova_exclusive_for_levels(levels) else {
        return 0;
    };
    let snoop = INTEL_VTD.snoop_control_supported();
    let (rmrrs, count) = INTEL_VTD.matching_rmrrs_for_bdf(0, device.bus, device.dev, device.func);

    let _slpt_guard = SLPT_MUTATION_LOCK.lock();
    let mut alloc = BuddyIommuFrameAlloc;
    let mut mapped_pages = 0u64;
    let safe = rmrrs.iter().take(count).flatten().filter(|rmrr| is_rmrr_safe_for_device_slpt(rmrr, max_iova));
    for addr in safe.flat_map(|rmrr| (rmrr.base_address..rmrr.end_exclusive).step_by(PAGE_SIZE)) {
        let (iova, phys) = (IovaAddr::new(addr), PhysAddr::new(addr));
        // SAFETY: `slpt_root` is a valid buddy-allocated SLPT root in the kernel physmap;
        // serialized by `SLPT_MUTATION_LOCK`.
        if unsafe { iommu_map_levels(slpt_root, levels, iova, phys, true, true, snoop, &mut alloc) }.is_ok() {
            mapped_pages += 1;
        }
    }
    mapped_pages
}

#[cfg(test)]
mod tests {
    use super::*;

    fn device(dev: u8) -> PciBdf {
        PciBdf::new(231, dev, 0)
    }

    fn members(domain: IommuDomainId) -> Option<u32> {
        IOMMU_DOMAINS.with_domain(domain, |domain| domain.device_count.load(core::sync::atomic::Ordering::Relaxed))
    }

    #[test]
    fn a_domain_lives_as_long_as_its_device() {
        let first = confine_for_kernel(device(1)).unwrap();
        // The same device again: the same domain, once.
        assert_eq!((confine_for_kernel(device(1)).unwrap(), members(first)), (first, Some(1)));
        let second = confine_for_kernel(device(2)).unwrap();
        assert_ne!(first, second, "two devices never share their memory");
        cut(device(1));
        assert_eq!((members(first), members(second)), (None, Some(1)));
        cut(device(1));
        cut(device(2));
        assert_eq!(members(second), None);
    }

    /// Without the hardware, addresses are the same: a driver sees no difference.
    #[test]
    fn addresses_are_physical() {
        IOVA_ALLOCATOR.enable_iommu();
        let domain = confine_for_kernel(device(3)).unwrap();
        allow(domain, 0x7_1234_5000, 3).unwrap();
        assert!(forbid(domain, 0x7_1234_6000).is_err(), "only what was given is taken back");
        forbid(domain, 0x7_1234_5000).unwrap();
        assert!(forbid(domain, 0x7_1234_5000).is_err());
        cut(device(3));
        assert!(allow(domain, 0x7_1234_5000, 1).is_err(), "nothing is given to a domain that is over");
    }
}
