//! # drivers/mod.rs
//!
//! Driver Framework GI-03 — Main entry point
//! Aggregates: IOMMU, DMA, PCI, MSI, MMIO, device claims

use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};

use pci_types;
use spin::RwLock;

pub mod device_claims;
pub mod device_server_ipc;
pub mod dma;
pub mod iommu;
mod pci_cfg;
mod pci_link;
pub mod pci_topology;

#[cfg(test)]
pub mod tests;

// Re-export key types and functions
pub use crate::memory::dma::core::types::IommuDomainId;
pub use device_claims::ClaimError;
pub use dma::{
    sys_dma_alloc_for_pid, sys_dma_free_for_pid, sys_mmio_map_for_pid, sys_mmio_unmap_for_pid,
};
pub use iommu::{
    domain_of_pid, ensure_domain_for_pid, iommu_init, pid_of_domain, release_domain_for_pid,
};
pub use pci_cfg::{is_pci_network_bdf, PciBarInfo, PciDeviceInfo};
pub use pci_topology::PciError as TopoError;

pub fn init() {
    iommu::iommu_init();
    dma::init_boot_tsc_khz();
    device_server_ipc::init();
}

// Error type s (to be unified with real driver errors eventually)
#[derive(Clone, Copy, Debug)]
pub enum MmioError {
    PermissionDenied,
    AlreadyMapped,
    OutOfMemory,
    NotMapped,
    InvalidParams,
}

#[derive(Clone, Copy, Debug)]
pub enum MsiError {
    NotFound,
    TableFull,
    AmbiguousClaim,
    NoSpace,
    InvalidParams,
}

#[derive(Clone, Copy, Debug)]
pub enum PciCfgError {
    NotClaimed,
    PermissionDenied,
    InvalidParams,
}

const MAX_MSI_HANDLES: usize = 256;

struct MsiLease {
    handle: u64,
    pid: u32,
    count: u16,
    configured_mask: u64,
}

static NEXT_MSI_HANDLE: AtomicU64 = AtomicU64::new(1);
static MSI_LEASES: RwLock<Vec<MsiLease>> = RwLock::new(Vec::new());

pub fn release_all_mmio_for_pid(pid: u32) -> usize {
    dma::revoke_all_mmio(pid);
    0
}

pub fn release_all_dma_for_pid(pid: u32) -> usize {
    dma::revoke_all_for_pid(pid)
}

pub fn release_all_msi_for_pid(pid: u32) -> usize {
    let mut leases = MSI_LEASES.write();
    let before = leases.len();
    leases.retain(|lease| lease.pid != pid);
    before - leases.len()
}

pub fn sys_dma_map(
    pid: u32,
    vaddr: usize,
    size: usize,
    dir: crate::memory::dma::core::types::DmaDirection,
) -> Result<crate::memory::dma::core::types::IovaAddr, crate::memory::dma::core::types::DmaError> {
    let domain = iommu::domain_of_pid(pid)
        .map_err(|_| crate::memory::dma::core::types::DmaError::NotInitialized)?;
    dma::sys_dma_map(pid, vaddr, size, dir, domain)
}

pub fn sys_dma_unmap(
    pid: u32,
    iova: crate::memory::dma::core::types::IovaAddr,
    domain: IommuDomainId,
) -> Result<(), crate::memory::dma::core::types::DmaError> {
    if pid != 0 {
        let expected = iommu::domain_of_pid(pid)
            .map_err(|_| crate::memory::dma::core::types::DmaError::NotInitialized)?;
        if expected != domain {
            return Err(crate::memory::dma::core::types::DmaError::InvalidParams);
        }
    }

    dma::sys_dma_unmap(iova, domain)
}

pub fn sys_dma_sync_for_pid(
    pid: u32,
    iova: crate::memory::dma::core::types::IovaAddr,
    size: usize,
    dir: crate::memory::dma::core::types::DmaDirection,
) -> Result<(), crate::memory::dma::core::types::DmaError> {
    dma::sys_dma_sync_for_pid(pid, iova, size, dir)
}

pub fn sys_pci_cfg_read_for_pid(pid: u32, offset: u16) -> Result<u32, PciCfgError> {
    pci_cfg::sys_pci_cfg_read_for_pid(pid, offset)
}

pub fn find_virtio_blk_mmio_bar() -> Option<usize> {
    pci_cfg::find_virtio_blk_mmio_bar()
}

pub fn find_virtio_blk_legacy_io_port() -> Option<u16> {
    pci_cfg::find_virtio_blk_legacy_io_port()
}

fn bdf_of(device: &PciDeviceInfo) -> device_claims::PciBdf {
    device_claims::PciBdf { bus: device.bus, dev: device.device, func: device.function }
}

/// Gives the function to the kernel for good: no process can claim it any more.
pub fn reserve_for_kernel(device: &PciDeviceInfo) {
    device_claims::reserve_for_kernel(bdf_of(device), &device.bars);
}

/// Lets a function used by the kernel answer and write to memory, or stops it. Its interrupt
/// line stays off: the kernel polls its disks.
pub fn set_kernel_device_active(device: &PciDeviceInfo, active: bool) {
    pci_cfg::set_kernel_device_active(bdf_of(device), active);
}

pub fn find_pci_device(
    vendor_filter: u16,
    device_filter: u16,
    class_filter: u16,
    subclass_filter: u16,
    index: u32,
) -> Option<PciDeviceInfo> {
    pci_cfg::find_pci_device(
        vendor_filter,
        device_filter,
        class_filter,
        subclass_filter,
        index,
    )
}

pub fn sys_pci_cfg_write_for_pid(pid: u32, offset: u16, value: u32) -> Result<(), PciCfgError> {
    pci_cfg::sys_pci_cfg_write_for_pid(pid, offset, value)
}

pub fn sys_pci_bus_master_for_pid(pid: u32, enable: bool) -> Result<(), PciCfgError> {
    pci_cfg::sys_pci_bus_master_for_pid(pid, enable)
}

pub fn wait_bus_master_quiesced_for_pid(pid: u32, timeout: u64) -> Result<bool, PciCfgError> {
    pci_cfg::wait_bus_master_quiesced_for_pid(pid, timeout)
}

pub fn sys_secondary_bus_reset_for_pid(pid: u32) -> Result<bool, PciCfgError> {
    pci_cfg::sys_secondary_bus_reset_for_pid(pid)
}

pub fn sys_wait_link_retraining_for_pid(pid: u32, timeout: u64) -> Result<bool, PciCfgError> {
    pci_link::wait_link_retraining_for_pid(pid, timeout)
}

pub fn sys_pci_claim(
    phys_base: crate::memory::core::types::PhysAddr,
    size: usize,
    pid: u32,
    bdf: Option<pci_types::PciAddress>,
    calling_pid: u32,
) -> Result<(), ClaimError> {
    let custom_bdf = bdf.map(|bdf| device_claims::PciBdf {
        bus: bdf.bus(),
        dev: bdf.device(),
        func: bdf.function(),
    });

    device_claims::sys_pci_claim(phys_base, size, pid, custom_bdf, calling_pid)
}

pub fn release_claims_for_pid(pid: u32) -> usize {
    device_claims::revoke_claims_for_pid(pid);
    0
}

pub fn release_claim_for_owner(pid: u32) -> usize {
    device_claims::revoke_claims_for_pid(pid);
    iommu::release_domain_for_pid(pid);
    0
}

#[inline]
fn bus_master_disable(pid: u32) {
    let _ = sys_pci_bus_master_for_pid(pid, false);
}

#[inline]
fn quiescence(pid: u32) {
    let needs_reset = match wait_bus_master_quiesced_for_pid(pid, 100) {
        Ok(true) => false,
        Ok(false) | Err(_) => true,
    };

    if !needs_reset {
        return;
    }

    if let Ok(true) = sys_secondary_bus_reset_for_pid(pid) {
        match sys_wait_link_retraining_for_pid(pid, 200) {
            Ok(true) => {}
            Ok(false) | Err(_) => {
                if let Ok(domain) = iommu::domain_of_pid(pid) {
                    iommu::force_disable_domain(domain);
                }
            }
        }
    }
}

#[inline]
fn revoke_dma(pid: u32) { dma::revoke_all_map_for_pid(pid); }
#[inline]
fn revoke_alloc(pid: u32) { dma::revoke_all_alloc_for_pid(pid); }
#[inline]
fn revoke_mmio(pid: u32) { dma::revoke_all_mmio(pid); }
#[inline]
fn revoke_irq(pid: u32) {
    crate::arch::x86_64::irq::routing::revoke_all_irq_for_pid(pid);
    let _ = release_all_msi_for_pid(pid);
}
#[inline]
fn revoke_claims(pid: u32) { device_claims::revoke_claims_for_pid(pid); }

pub fn driver_do_exit(pid: u32) {
    bus_master_disable(pid);
    quiescence(pid);
    iommu::revoke_nic_vtd_for_pid(pid);
    revoke_dma(pid);
    revoke_alloc(pid);
    revoke_mmio(pid);
    revoke_irq(pid);
    revoke_claims(pid);
    iommu::release_domain_for_pid(pid);
}

pub fn sys_msi_alloc_for_pid(pid: u32, count: u16) -> Result<u64, MsiError> {
    if count == 0 || count as usize > u64::BITS as usize {
        return Err(MsiError::InvalidParams);
    }

    if device_claims::bdf_of_pid(pid).is_none() {
        return Err(MsiError::AmbiguousClaim);
    }

    let mut leases = MSI_LEASES.write();
    if leases.len() >= MAX_MSI_HANDLES {
        return Err(MsiError::TableFull);
    }

    let handle = NEXT_MSI_HANDLE.fetch_add(1, Ordering::Relaxed);
    leases.push(MsiLease {
        handle,
        pid,
        count,
        configured_mask: 0,
    });
    Ok(handle)
}

pub fn sys_msi_config_for_pid(pid: u32, handle: u64, vector_idx: u16) -> Result<(), MsiError> {
    let mut leases = MSI_LEASES.write();
    let Some(lease) = leases.iter_mut().find(|lease| lease.handle == handle) else {
        return Err(MsiError::NotFound);
    };

    if lease.pid != pid {
        return Err(MsiError::NotFound);
    }
    if vector_idx >= lease.count {
        return Err(MsiError::InvalidParams);
    }

    lease.configured_mask |= 1u64 << vector_idx;
    Ok(())
}

pub fn sys_msi_free_for_pid(pid: u32, handle: u64) -> Result<(), MsiError> {
    let mut leases = MSI_LEASES.write();
    let Some(pos) = leases
        .iter()
        .position(|lease| lease.handle == handle && lease.pid == pid)
    else {
        return Err(MsiError::NotFound);
    };

    leases.remove(pos);
    Ok(())
}

pub fn sys_pci_set_topology(
    bdf: pci_types::PciAddress,
    parent: pci_types::PciAddress,
) -> Result<(), TopoError> {
    let custom_child = pci_topology::PciBdf {
        bus: bdf.bus(),
        dev: bdf.device(),
        func: bdf.function(),
    };

    let custom_parent = pci_topology::PciBdf {
        bus: parent.bus(),
        dev: parent.device(),
        func: parent.function(),
    };

    pci_topology::register_bridge_link(custom_child, custom_parent)
}
pub fn sys_pci_get_topology(pid: u32, _dev: u32) -> Result<(u32, u16), TopoError> {
    let Some(child) = device_claims::bdf_of_pid(pid) else {
        return Err(TopoError::TopologyTableFull);
    };
    let Some(parent) = pci_topology::get_parent_bridge(pci_topology::PciBdf {
        bus: child.bus,
        dev: child.dev,
        func: child.func,
    }) else {
        return Err(TopoError::TopologyTableFull);
    };

    let encoded = ((parent.bus as u32) << 8) | ((parent.dev as u32) << 3) | parent.func as u32;
    Ok((encoded, 0))
}
