// kernel/src/memory/dma/iommu/intel_vtd
//
// Intel VT-d (Virtualization Technology for Directed I/O) driver.
// Implements ACPI DMAR discovery (DRHD + RMRR + PCI Device Scopes),
// Root/Context Table configuration (strict TT_TRANSLATED support for NICs,
// never passthrough), real hardware DMA translation activation (`GCMD.SRTP` + `GCMD.TE`),
// spec-compliant Register-Based Context/IOTLB invalidation (`CCMD` + `ECAP.IRO` `IOTLB_REG`),
// non-coherent cache-line flushing (`ECAP.C == 0`), and hardware DMAR fault record
// polling (`FSTS` + `CAP.FRO` `FRCD_REG`).
//
// Reference: Intel VT-d Architecture Specification, Rev 3.4.

mod discover;
mod dmar;
mod regs;
mod tables;
#[cfg(test)]
mod tests;
mod unit;
mod vtd;

pub use discover::is_pci_network_device;
#[cfg(all(target_arch = "x86_64", target_os = "none"))]
pub use discover::init_from_acpi_dmar;
#[cfg(not(all(target_arch = "x86_64", target_os = "none")))]
pub use discover::init_from_acpi_dmar;
pub use dmar::{
    DMAR_DRHD_FLAG_INCLUDE_PCI_ALL, DMAR_SCOPE_PCI_ENDPOINT, DMAR_SCOPE_PCI_SUB_HIERARCHY,
    DMAR_TYPE_DRHD, DMAR_TYPE_RMRR, DmarDeviceScope, DmarDrhdEntry, DmarRmrrRegion, MAX_DMAR_SCOPES,
    MAX_DMAR_TABLE_LEN, MAX_DRHD, MAX_RMRR, ParsedDmarTable,
    is_phys_range_protected_from_device_dma, is_rmrr_safe_for_device_slpt, parse_dmar_table_bytes,
};
pub use regs::{
    VTD_PASSTHROUGH_DOMAIN_ID, VTD_TRANSLATED_DID_OFFSET, VtdHardwareFault, gcmd_bits,
    vtd_fault_reason, vtd_regs,
};
pub use tables::{ContextEntry, ContextTable, RootEntry, RootTable, vtd_clflush_if_incoherent};
pub use unit::DmarUnit;
pub use vtd::{INTEL_VTD, IntelVtd};
