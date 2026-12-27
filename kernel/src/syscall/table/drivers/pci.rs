//! The devices of the PCI bus: found, claimed, configured.

use super::super::common::*;
use crate::memory::core::PhysAddr;
use crate::process::core::pid::Pid;
use crate::syscall::numbers::*;
use crate::syscall::validation::write_user_typed;

use super::arguments::{
    claim_error_to_errno, parse_pci_address, pci_cfg_error_to_errno, topo_error_to_errno,
};
use super::policy::{is_pci_claim_authorized, is_pci_topology_authorized};

/// ABI GI-03: `sys_pci_cfg_read(offset)` for claimed device of calling PID.
pub fn sys_pci_cfg_read(offset: u64, _a2: u64, _a3: u64, _a4: u64, _a5: u64, _a6: u64) -> i64 {
    stat_inc(SYS_PCI_CFG_READ);

    if offset > u16::MAX as u64 {
        return EINVAL;
    }

    let caller_pid = crate::syscall::fast_path::syscall_current_pid();
    if caller_pid == 0 {
        return EACCES;
    }

    match crate::drivers::sys_pci_cfg_read_for_pid(caller_pid, offset as u16) {
        Ok(value) => value as i64,
        Err(err) => pci_cfg_error_to_errno(err),
    }
}

/// ABI GI-03: `sys_pci_cfg_write(offset, value)` for claimed device of calling PID.
pub fn sys_pci_cfg_write(offset: u64, value: u64, _a3: u64, _a4: u64, _a5: u64, _a6: u64) -> i64 {
    stat_inc(SYS_PCI_CFG_WRITE);

    if offset > u16::MAX as u64 || value > u32::MAX as u64 {
        return EINVAL;
    }

    let caller_pid = crate::syscall::fast_path::syscall_current_pid();
    if caller_pid == 0 {
        return EACCES;
    }

    match crate::drivers::sys_pci_cfg_write_for_pid(caller_pid, offset as u16, value as u32) {
        Ok(()) => 0,
        Err(err) => pci_cfg_error_to_errno(err),
    }
}

/// ABI GI-03: `sys_pci_bus_master(enable)` for claimed device of calling PID.
pub fn sys_pci_bus_master(enable: u64, _a2: u64, _a3: u64, _a4: u64, _a5: u64, _a6: u64) -> i64 {
    stat_inc(SYS_PCI_BUS_MASTER);

    if enable > 1 {
        return EINVAL;
    }

    let caller_pid = crate::syscall::fast_path::syscall_current_pid();
    if caller_pid == 0 {
        return EACCES;
    }

    match crate::drivers::sys_pci_bus_master_for_pid(caller_pid, enable != 0) {
        Ok(()) => 0,
        Err(err) => pci_cfg_error_to_errno(err),
    }
}

/// ABI GI-03 : `sys_pci_claim(phys_addr, size, owner_pid, bdf_raw, has_bdf)`.
pub fn sys_pci_claim(
    phys_addr: u64,
    size: u64,
    owner_pid: u64,
    bdf_raw: u64,
    has_bdf: u64,
    _a6: u64,
) -> i64 {
    stat_inc(SYS_PCI_CLAIM);
    if phys_addr == 0
        || size == 0
        || size > usize::MAX as u64
        || phys_addr.checked_add(size).is_none()
        || owner_pid == 0
        || owner_pid > u32::MAX as u64
    {
        return EINVAL;
    }

    let caller_pid = crate::syscall::fast_path::syscall_current_pid();
    let owner_pid = owner_pid as u32;
    let caller_class = crate::security::service_class_of(Pid(caller_pid));
    let owner_class = crate::security::service_class_of(Pid(owner_pid));
    let caller_restrictions = crate::security::zero_trust::process_restrictions(caller_pid);
    let owner_restrictions = crate::security::zero_trust::process_restrictions(owner_pid);
    if let Err(errno) = is_pci_claim_authorized(
        caller_pid,
        caller_class,
        caller_restrictions,
        owner_pid,
        owner_class,
        owner_restrictions,
    ) {
        return errno;
    }

    let bdf = if has_bdf != 0 {
        Some(parse_pci_address(bdf_raw))
    } else {
        None
    };

    if bdf.is_none()
        && owner_pid == caller_pid
        && caller_class == crate::security::ServiceClass::FbServer
        && crate::arch::x86_64::framebuffer_early::user_framebuffer_contains(phys_addr, size)
    {
        return match crate::drivers::device_claims::claim_trusted_mmio_for_pid(
            PhysAddr::new(phys_addr),
            size as usize,
            owner_pid,
        ) {
            Ok(()) => {
                if crate::drivers::iommu::ensure_domain_for_pid(owner_pid).is_err() {
                    let _ = crate::drivers::release_claim_for_owner(owner_pid);
                    return EAGAIN;
                }
                0
            }
            Err(err) => claim_error_to_errno(err),
        };
    }

    match crate::drivers::sys_pci_claim(
        PhysAddr::new(phys_addr),
        size as usize,
        owner_pid,
        bdf,
        caller_pid,
    ) {
        Ok(()) => {
            let bind_res = if let Some(pci_addr) = bdf {
                let device = crate::memory::dma::iommu::PciBdf::new(pci_addr.bus(), pci_addr.device(), pci_addr.function());
                if crate::drivers::is_pci_network_bdf(
                    pci_addr.bus(),
                    pci_addr.device(),
                    pci_addr.function(),
                ) {
                    if crate::drivers::device_claims::is_first_claim(owner_pid) {
                        crate::drivers::iommu::confine::silence(device);
                    }
                    crate::security::exoseal::ensure_nic_translated_domain_for_bdf(
                        pci_addr.bus(),
                        pci_addr.device(),
                        pci_addr.function(),
                    )
                    .ok_or(())
                    .and_then(|nic_dom| {
                        crate::drivers::iommu::bind_pid_to_nic_domain(owner_pid, nic_dom, true)
                    })
                } else {
                    crate::drivers::iommu::ensure_domain_for_pid(owner_pid).and_then(|domain| {
                        crate::drivers::iommu::confine::confine(device, domain).map(|()| domain).map_err(|_| ())
                    })
                }
            } else {
                crate::drivers::iommu::ensure_domain_for_pid(owner_pid)
            };
            if bind_res.is_err() {
                let _ = crate::drivers::release_claim_for_owner(owner_pid);
                return EAGAIN;
            }
            0
        }
        Err(err) => claim_error_to_errno(err),
    }
}

/// Canonical GI-03 ABI: `sys_pci_set_topology(child_bdf_raw, parent_bdf_raw)`.
pub fn sys_pci_set_topology(
    bdf_raw: u64,
    parent_bdf_raw: u64,
    has_parent: u64,
    _a4: u64,
    _a5: u64,
    _a6: u64,
) -> i64 {
    stat_inc(SYS_PCI_SET_TOPOLOGY);

    if has_parent == 0 {
        return EINVAL;
    }

    let caller_pid = crate::syscall::fast_path::syscall_current_pid();
    let caller_class = crate::security::service_class_of(Pid(caller_pid));
    let caller_restrictions = crate::security::zero_trust::process_restrictions(caller_pid);
    let address = parse_pci_address(bdf_raw);
    let parent_bridge = parse_pci_address(parent_bdf_raw);

    if let Err(errno) = is_pci_topology_authorized(
        caller_pid,
        caller_class,
        caller_restrictions,
        address,
        parent_bridge,
    ) {
        return errno;
    }

    match crate::drivers::sys_pci_set_topology(address, parent_bridge) {
        Ok(()) => 0,
        Err(err) => topo_error_to_errno(err),
    }
}

/// ABI GI-03 : `sys_pci_find_device(vendor, device, class, subclass, index, out_ptr)`.
///
/// `vendor`/`device` set to 0 mean wildcard. `class`/`subclass` set to a value
/// greater than 255 mean wildcard. The result is written into
/// `PciDeviceInfo` in userspace and contains the BDF, IRQ, and BAR0.
pub fn sys_pci_find_device(
    vendor_filter: u64,
    device_filter: u64,
    class_filter: u64,
    subclass_filter: u64,
    index: u64,
    out_ptr: u64,
) -> i64 {
    stat_inc(SYS_PCI_FIND_DEVICE);

    if vendor_filter > u16::MAX as u64
        || device_filter > u16::MAX as u64
        || class_filter > u16::MAX as u64
        || subclass_filter > u16::MAX as u64
        || index > u32::MAX as u64
        || out_ptr == 0
    {
        return EINVAL;
    }

    let caller_pid = crate::syscall::fast_path::syscall_current_pid();
    if caller_pid == 0 {
        return EACCES;
    }
    let caller_restrictions = crate::security::zero_trust::process_restrictions(caller_pid);
    if (caller_restrictions
        & (crate::security::zero_trust::restriction_flags::SANDBOX_FULL
            | crate::security::zero_trust::restriction_flags::NO_RING1_CRITICAL_IPC))
        != 0
    {
        return EPERM;
    }
    let caller_class = crate::security::service_class_of(Pid(caller_pid));
    if !crate::security::ipc_policy::is_ring1_trusted_class(caller_class) {
        return EACCES;
    }

    let Some(info) = crate::drivers::find_pci_device(
        vendor_filter as u16,
        device_filter as u16,
        class_filter as u16,
        subclass_filter as u16,
        index as u32,
    ) else {
        return ENOENT;
    };

    match write_user_typed::<crate::drivers::PciDeviceInfo>(out_ptr, info) {
        Ok(()) => 0,
        Err(err) => err.to_errno(),
    }
}
