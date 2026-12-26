// kernel/src/memory/dma/mod.rs
//
// Complete DMA module — Exo-OS Direct Memory Access subsystem.
//
// Architecture:
//   core/       — types, descriptors, IOVA mapping, wakeup interface
//   iommu/      — domains, IOMMU page tables, Intel VT-d, AMD-Vi
//   channels/   — channel manager
//   ops/        — memcpy, memset, scatter-gather
//   completion/ — completion manager + wakeup
//   engines/    — hardware drivers (I/OAT, DSA, AHCI, NVMe, VirtIO)
//   stats/      — per-engine DMA counters

pub mod core;
pub mod iommu;

// ─────────────────────────────────────────────────────────────────────────────
// PUBLIC RE-EXPORTS
// ─────────────────────────────────────────────────────────────────────────────

pub use core::wakeup_iface::register_wakeup_handler;
