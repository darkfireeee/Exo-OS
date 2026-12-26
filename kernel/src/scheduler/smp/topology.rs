// kernel/src/scheduler/smp/topology.rs
//
// ═══════════════════════════════════════════════════════════════════════════════
// SMP/NUMA topology — detection and access to inter-CPU distances
// ═══════════════════════════════════════════════════════════════════════════════

use core::sync::atomic::{AtomicU32, Ordering};

// ─────────────────────────────────────────────────────────────────────────────
// Constants --- static limits (.bss tables, no_alloc)
// ─────────────────────────────────────────────────────────────────────────────

pub const MAX_CPUS: usize = 256;
pub const MAX_NODES: usize = 16;

// ─────────────────────────────────────────────────────────────────────────────
// Topological data
// ─────────────────────────────────────────────────────────────────────────────

/// Number of logical CPUs detected.
static NR_CPUS: AtomicU32 = AtomicU32::new(1);
/// Number of NUMA nodes detected.
static NR_NODES: AtomicU32 = AtomicU32::new(1);

/// NUMA distance matrix NR_NODES × NR_NODES.
/// distance[node_a][node_b]: inter-node migration cost (1 = local, >1 = distant).
static mut NUMA_DISTANCE: [[u8; MAX_NODES]; MAX_NODES] = [[1u8; MAX_NODES]; MAX_NODES];

// ─────────────────────────────────────────────────────────────────────────────
// Initialization (called from scheduler::init by BSP)
// ─────────────────────────────────────────────────────────────────────────────

/// Initializes SMP topology.
///
/// # Safety
/// Must be called before any other access to topology tables,
/// and before AP activation.
pub unsafe fn init(nr_cpus: usize, nr_nodes: usize) {
    let nr_cpus = nr_cpus.min(MAX_CPUS);
    let nr_nodes = nr_nodes.min(MAX_NODES);
    NR_CPUS.store(nr_cpus as u32, Ordering::Release);
    NR_NODES.store(nr_nodes as u32, Ordering::Release);

    // Local distance = 10 (SLIT standard), distant = 20.
    for a in 0..nr_nodes {
        for b in 0..nr_nodes {
            NUMA_DISTANCE[a][b] = if a == b { 10 } else { 20 };
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Accessors (read-only after init)
// ─────────────────────────────────────────────────────────────────────────────

pub fn nr_cpus() -> usize {
    NR_CPUS.load(Ordering::Relaxed) as usize
}
