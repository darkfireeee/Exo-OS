//! # memory/dma/iommu — Layer 0 Hardware IOMMU Engine
//!
//! Owns VT-d (`intel_vtd`), AMD-Vi (`amd_iommu`), I/O page tables (`page_table`),
//! and hardware domain descriptors (`domain`).
//! Per-PID ownership leases and fault queues live above in `crate::drivers::iommu`.

pub mod amd_iommu;
pub mod domain;
pub mod intel_vtd;
pub mod page_table;

pub use amd_iommu::AMD_IOMMU;
pub use domain::{
    DomainType, PciBdf, IDENTITY_DOMAIN_ID, IOMMU_DOMAINS,
};
pub use intel_vtd::{
    is_pci_network_device, INTEL_VTD,
};
