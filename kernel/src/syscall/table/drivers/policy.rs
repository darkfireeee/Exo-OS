//! Which driver may ask for what.

use crate::memory::dma::core::types::IommuDomainId;
use crate::process::core::pid::Pid;
use crate::syscall::numbers::*;
use pci_types::PciAddress;

/// Decision of the network DMA isolation policy for one `sys_dma_alloc` call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum NetDmaPolicy {
    /// Caller is neither a NIC driver nor `network_server`: policy not applicable.
    NotNetwork,
    /// Caller allocates inside the NIC domain and VT-d translates it in hardware.
    Isolated,
    /// No VT-d hardware at all: legacy passthrough is tolerated (non-strict build only).
    PassthroughTolerated,
    /// Fail-closed: the DMA would escape hardware isolation.
    Denied,
}

/// Network DMA isolation policy (network/TLS plan, phase 0).
///
/// - VT-d present but the caller's domain is not the hardware-translated NIC domain:
///   always denied. On a machine able to isolate, `sys_dma_alloc_for_pid` must never
///   fall back to `BYPASS_IOMMU` for network buffers.
/// - No VT-d hardware: denied under `strict_net_dma`, tolerated otherwise so the
///   default `make qemu` workflow (no `-device intel-iommu`) keeps its network.
#[inline]
pub(super) fn network_dma_policy(
    is_network_caller: bool,
    hw_isolated: bool,
    vtd_present: bool,
    strict: bool,
) -> NetDmaPolicy {
    if !is_network_caller {
        NetDmaPolicy::NotNetwork
    } else if hw_isolated {
        NetDmaPolicy::Isolated
    } else if vtd_present || strict {
        NetDmaPolicy::Denied
    } else {
        NetDmaPolicy::PassthroughTolerated
    }
}

/// True if `pid` allocates DMA memory that a NIC will access: `network_server`
/// (NetGrant RX/TX pools) or the owner of a claimed PCI network function.
pub(super) fn is_network_dma_caller(pid: u32) -> bool {
    if crate::security::service_class_of(Pid(pid)) == crate::security::ServiceClass::NetworkServer {
        return true;
    }
    crate::drivers::device_claims::bdf_of_pid(pid)
        .map(|bdf| crate::drivers::is_pci_network_bdf(bdf.bus, bdf.dev, bdf.func))
        .unwrap_or(false)
}

/// True if `domain` is the NIC domain, active, `Translated` with a real SLPT, and
/// the NIC context entry was programmed `TT_TRANSLATED` in VT-d hardware.
pub(super) fn network_dma_hw_isolated(domain: IommuDomainId) -> bool {
    use crate::memory::dma::iommu::{DomainType, IOMMU_DOMAINS};

    if !crate::security::exoseal::nic_hardware_translated() {
        return false;
    }
    if crate::security::exoseal::active_nic_domain_id() != Some(domain) {
        return false;
    }
    IOMMU_DOMAINS
        .with_domain(domain, |d| {
            d.is_active()
                && d.domain_type == DomainType::Translated
                && d.page_table_phys().is_some()
        })
        .unwrap_or(false)
}

#[inline]
pub(super) fn vtd_hardware_present() -> bool {
    let vtd = &crate::memory::dma::iommu::intel_vtd::INTEL_VTD;
    vtd.is_initialized() && vtd.unit_count() > 0
}

pub(super) static NET_DMA_PASSTHROUGH_WARNED: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);

/// Hardware driver classes authorized to own a claimed PCI/MMIO device and
/// configure bridge topology. Strictly mirrors `exo_device_server::claim_validator`.
#[inline]
fn is_pci_hardware_driver_class(class: crate::security::ServiceClass) -> bool {
    matches!(
        class,
        crate::security::ServiceClass::VirtioDriver
            | crate::security::ServiceClass::NetworkServer
            | crate::security::ServiceClass::FbServer
            | crate::security::ServiceClass::AudioServer
            | crate::security::ServiceClass::UsbServer
            | crate::security::ServiceClass::Ps2Driver
    )
}

#[inline]
pub(super) fn is_pci_claim_authorized(
    caller_pid: u32,
    caller_class: crate::security::ServiceClass,
    caller_restrictions: u64,
    owner_pid: u32,
    owner_class: crate::security::ServiceClass,
    owner_restrictions: u64,
) -> Result<(), i64> {
    use crate::security::zero_trust::restriction_flags;
    use crate::security::ServiceClass;

    if caller_pid == 0 {
        return Err(EACCES);
    }
    let forbidden = restriction_flags::SANDBOX_FULL | restriction_flags::NO_RING1_CRITICAL_IPC;
    if (caller_restrictions & forbidden) != 0 || (owner_restrictions & forbidden) != 0 {
        return Err(EPERM);
    }

    if owner_pid == caller_pid {
        if is_pci_hardware_driver_class(caller_class)
            || matches!(
                caller_class,
                ServiceClass::InitServer | ServiceClass::DeviceServer
            )
        {
            return Ok(());
        }
        return Err(EACCES);
    }

    // Cross-PID claim delegation is restricted strictly to the control plane
    // (`init_server` or `device_server`) targeting an authorized hardware driver.
    if matches!(
        caller_class,
        ServiceClass::InitServer | ServiceClass::DeviceServer
    ) && is_pci_hardware_driver_class(owner_class)
        && owner_pid > 2
    {
        Ok(())
    } else {
        Err(EACCES)
    }
}

#[inline]
pub(super) fn is_pci_topology_authorized(
    caller_pid: u32,
    caller_class: crate::security::ServiceClass,
    caller_restrictions: u64,
    child: PciAddress,
    parent: PciAddress,
) -> Result<(), i64> {
    use crate::security::zero_trust::restriction_flags;
    use crate::security::ServiceClass;

    if caller_pid == 0 {
        return Err(EACCES);
    }
    let forbidden = restriction_flags::SANDBOX_FULL | restriction_flags::NO_RING1_CRITICAL_IPC;
    if (caller_restrictions & forbidden) != 0 {
        return Err(EPERM);
    }
    if !matches!(
        caller_class,
        ServiceClass::InitServer | ServiceClass::DeviceServer | ServiceClass::ExoShield
    ) && !is_pci_hardware_driver_class(caller_class)
    {
        return Err(EACCES);
    }
    if child == parent {
        return Err(EINVAL);
    }
    Ok(())
}

/// `framebuffer_info(out)` -> boot framebuffer info for Ring1 fb_server.
/// SYS_FRAMEBUFFER_INFO — exposed only to trusted Ring1 processes.
///
/// SECURITY: This syscall returns the physical address of the framebuffer.
/// Only the first caller (fb_server) is authorized; any other PID
/// receives EACCES. The authorization is stored in FB_INFO_AUTHORIZED_PID.
pub(super) static FB_INFO_AUTHORIZED_PID: core::sync::atomic::AtomicU32 =
    core::sync::atomic::AtomicU32::new(0);

pub(super) fn is_framebuffer_info_authorized(
    caller_pid: u32,
    caller_class: crate::security::ServiceClass,
    caller_restrictions: u64,
) -> Result<(), i64> {
    use crate::security::zero_trust::restriction_flags;
    use crate::security::ServiceClass;

    if caller_pid == 0 {
        return Err(EACCES);
    }
    let forbidden = restriction_flags::SANDBOX_FULL | restriction_flags::NO_RING1_CRITICAL_IPC;
    if (caller_restrictions & forbidden) != 0 {
        return Err(EPERM);
    }
    match caller_class {
        ServiceClass::FbServer | ServiceClass::InitServer => Ok(()),
        _ => Err(EACCES),
    }
}
