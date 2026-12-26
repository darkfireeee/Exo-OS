// ipc/shared_memory/mod.rs — Root module for IPC shared memory in Exo-OS
//
// This module exposes the complete shared memory management API:
//   - page      : ShmPage, PageFlags, PhysAddr (elementary blocks)
//   - pool      : static pool of 256 pre-allocated pages, lock-free CAS
//   - descriptor: ShmDescriptor, global directory MAX_SHM_REGIONS=1024
//   - mapping   : region <-> process virtual space association
//   - allocator : size-class allocation (Small/Medium/Large/Huge)
//   - numa_aware: NUMA-affinity allocation (up to 8 nodes)

pub mod descriptor;
pub mod mapping;
pub mod memory_bridge;
pub mod numa_aware;
pub mod page;
pub mod pool;

// ---------------------------------------------------------------------------
// Re-exports
// ---------------------------------------------------------------------------

// Page primitives

// Page pool

// Region descriptors

// Virtual mapping

// Size-class allocator

// NUMA-aware
