// kernel/src/scheduler/smp/topology.rs
//
// ═══════════════════════════════════════════════════════════════════════════════
// How many processors this machine has
// ═══════════════════════════════════════════════════════════════════════════════

use core::sync::atomic::{AtomicU32, Ordering};

// ─────────────────────────────────────────────────────────────────────────────
// Constants --- static limits (.bss tables, no_alloc)
// ─────────────────────────────────────────────────────────────────────────────

pub const MAX_CPUS: usize = 256;

// ─────────────────────────────────────────────────────────────────────────────
// Topological data
// ─────────────────────────────────────────────────────────────────────────────

/// Number of logical CPUs detected.
#[link_section = ".data.settled"]
static NR_CPUS: AtomicU32 = AtomicU32::new(1);

// ─────────────────────────────────────────────────────────────────────────────
// Initialization (called from scheduler::init by BSP)
// ─────────────────────────────────────────────────────────────────────────────

/// Initializes SMP topology.
///
/// # Safety
/// Must be called before any other access to topology tables,
/// and before AP activation.
pub unsafe fn init(nr_cpus: usize) {
    NR_CPUS.store(nr_cpus.min(MAX_CPUS) as u32, Ordering::Release);
}

// ─────────────────────────────────────────────────────────────────────────────
// Accessors (read-only after init)
// ─────────────────────────────────────────────────────────────────────────────

pub fn nr_cpus() -> usize {
    NR_CPUS.load(Ordering::Relaxed) as usize
}
