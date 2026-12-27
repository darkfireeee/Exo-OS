//! # memory/dma/iommu — Layer 0 Hardware IOMMU Engine
//!
//! Owns VT-d (`intel_vtd`), I/O page tables (`page_table`),
//! and hardware domain descriptors (`domain`). AMD-Vi is not driven: on an AMD machine no device is confined.
//! Per-PID ownership leases and fault queues live above in `crate::drivers::iommu`.

pub mod domain;
pub mod intel_vtd;
pub mod page_table;

pub use domain::{
    DomainType, PciBdf, IDENTITY_DOMAIN_ID, IOMMU_DOMAINS,
};
pub use intel_vtd::{
    is_pci_network_device, INTEL_VTD,
};
