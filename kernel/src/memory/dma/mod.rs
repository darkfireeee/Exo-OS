// kernel/src/memory/dma/mod.rs
//
// Complete DMA module — Exo-OS Direct Memory Access subsystem.
//
// Architecture:
//   core/       — types, descriptors, IOVA mapping
//   iommu/      — domains, IOMMU page tables, Intel VT-d, AMD-Vi

pub mod core;
pub mod iommu;
