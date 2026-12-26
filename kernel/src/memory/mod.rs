// kernel/src/memory/mod.rs
//
// ═══════════════════════════════════════════════════════════════════════════════
// MEMORY MODULE — Exo-OS Memory Subsystem Root (Layer 0)
// ═══════════════════════════════════════════════════════════════════════════════
//
// Full hierarchy:
//
//   memory/
//   ├── core/         — types, constants, layout, addresses
//   ├── physical/     — buddy, zones, frame descriptors, SLUB, NUMA-aware
//   ├── virt/         — page tables, VMA, address spaces, fault handler
//   ├── heap/         — global allocator, vmalloc, per-CPU magazine
//   ├── dma/          — DMA channels, IOMMU (VT-d / AMD-Vi), completion
//   ├── swap/         — swap backend, CLOCK eviction policy
//   ├── cow/          — lock-free COW tracker
//   ├── huge_pages/   — 2 MiB THP
//   ├── protection/   — NX, SMEP, SMAP, PKU
//   ├── integrity/    — canary, guard pages, KASAN-lite
//   ├── numa/         — nodes, distances, policy, migration
//   └── utils/        — futex table (UNIQUE), shrinker
//
// Architecture rules (docs/recast/regle_bonus.md):
//   • LAYER 0: no scheduler/process/ipc/fs dependencies.
//   • Lock ordering: Memory → Scheduler → Security → IPC → FS.
//   • RULE IA-KERNEL-01: static .rodata tables only.
//   • RULE EMERGENCY-01: EmergencyPool initialized FIRST.
//   • DmaWakeupHandler trait: defined here, implemented by process/.
//   • FutexTable: UNIQUE SINGLETON in this module.
//
// Initialization order:
//   Phase 1  — physical::allocator init_phase1..4 (buddy + SLUB + NUMA)
//   Phase 2  — virtual address spaces (KERNEL_AS.init() via arch/boot)
//   Phase 3  — heap (#[global_allocator] already active via static)
//   Phase 4  — DMA subsystem
//   Phase 5  — protection (NX/SMEP/SMAP/PKU)
//   Phase 6  — integrity (canary/guard/KASAN)
//   Phase 7  — utils (futex/OOM/shrinker)
//   Phase 8  — numa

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
pub mod swap;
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

// Heap — global allocator (SLUB / vmalloc).

// DMA — wakeup trait injected by process/.

// Swap.

// COW.

// Huge pages (THP 2 MiB).

// Hardware protection (NX / SMEP / SMAP / PKU).

// Integrity (canary / guard pages / KASAN-lite).

// NUMA — policy from numa::policy (distinct from physical::allocator::NumaPolicy).

// Utils (UNIQUE futex table + shrinker). Who dies when memory runs out: `process::oom`.
