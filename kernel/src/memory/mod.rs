// kernel/src/memory/mod.rs
//
// ═══════════════════════════════════════════════════════════════════════════════
// MEMORY MODULE — Exo-OS Memory Subsystem Root (Layer 0)
// ═══════════════════════════════════════════════════════════════════════════════
//
//   memory/
//   ├── core/         — types, constants, layout, addresses
//   ├── physical/     — buddy, zones, frame descriptors, pools of each CPU, SLUB
//   ├── virt/         — page tables, VMA, address spaces, fault handler
//   ├── heap/         — global allocator, vmalloc
//   ├── dma/          — IOVA mappings, IOMMU (Intel VT-d)
//   ├── cow/          — pages shared since a `fork`
//   ├── protection/   — NX, SMEP, SMAP, UMIP
//   ├── integrity/    — guard entries
//   └── utils/        — futex table (the only one)
//
// Who dies when memory runs out: `process/oom.rs`.

#![allow(clippy::module_inception)]

// ─────────────────────────────────────────────────────────────────────────────
// Submodules
// ─────────────────────────────────────────────────────────────────────────────

pub mod core;
pub mod physical;
// "virtual" is a reserved Rust keyword: the virtual/ directory is
// declared as public module `virt` via the #[path] attribute.
pub mod cow;
pub mod dma;
pub mod heap;
pub mod integrity;
pub mod protection;
pub mod utils;
#[path = "virtual/mod.rs"]
pub mod virt;

// ─────────────────────────────────────────────────────────────────────────────
// Top-level re-exports (module public API)
// ─────────────────────────────────────────────────────────────────────────────

// Core types — exported first as all others depend on them.
pub use self::core::{
    phys_to_virt, AllocError, AllocFlags, Frame, PageFlags, PhysAddr, VirtAddr, PAGE_SIZE,
};

// Physical allocator — frame allocation API.
pub use physical::{alloc_page, alloc_pages, free_page, free_pages};
