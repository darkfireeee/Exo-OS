//! # memory/dma/iommu — Layer 0 Hardware IOMMU Engine
//!
//! Owns VT-d (`intel_vtd`), AMD-Vi (`amd_iommu`), I/O page tables (`page_table`),
//! and hardware domain descriptors (`domain`).
//! Per-PID ownership leases and fault queues live above in `crate::drivers::iommu`.

pub mod amd_iommu;
pub mod domain;
pub mod intel_vtd;
pub mod page_table;

pub use amd_iommu::{AmdDte, AmdIommuCmd, AmdIommuController, AMD_IOMMU};
pub use domain::{
    DomainType, IommuDomain, IommuDomainTable, PciBdf, IDENTITY_DOMAIN_ID, IOMMU_DOMAINS,
    MAX_DOMAINS,
};
pub use intel_vtd::{
    is_boot_trusted_pci_device, is_pci_network_device, is_phys_range_protected_from_device_dma,
    is_rmrr_safe_for_device_slpt, parse_dmar_table_bytes, ContextEntry, ContextTable,
    DmarDeviceScope, DmarDrhdEntry, DmarRmrrRegion, DmarUnit, IntelVtd, ParsedDmarTable,
    RootEntry, RootTable, VtdHardwareFault, INTEL_VTD,
};
pub use page_table::{
    iommu_free_tree_levels, iommu_map, iommu_map_levels, iommu_unmap, iommu_unmap_levels,
    iommu_walk, iommu_walk_levels, BuddyIommuFrameAlloc, IommuEntry, IommuFrameAlloc,
    IommuPageTable, IommuWalkResult, SLPT_LEVELS_39BIT, SLPT_LEVELS_48BIT,
};
