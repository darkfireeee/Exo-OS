// kernel/src/memory/physical/allocator/numa_hints.rs
//
// NUMA types and topology — boot data, no AI heuristics.
// Layer 0 — no external dependencies.
//
// This module replaces the old ai_hints.rs. It retains only:
//   • NumaNode / SizeClass : fundamental NUMA types
//   • NUMA_DISTANCE_TABLE   : inter-node distances (ACPI SLIT)
//   • CPU_TO_NUMA + TOPO_READY : CPU->node mapping provided by ACPI/SRAT at boot
//   • numa_distance / cpu_numa_node / set_numa_topology : public API
//
// What was removed compared to ai_hints.rs:
//   • NUMA_HINT_TABLE (per-cpu/size-class lookup table -> AI heuristic)
//   • hint_numa_node() (AI request)
//   • HINTS_ENABLED / HintStats / HINT_STATS / set_hints_enabled() / stats()

// ─────────────────────────────────────────────────────────────────────────────
// NUMA TYPES
// ─────────────────────────────────────────────────────────────────────────────

/// NUMA node identifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[repr(transparent)]
pub struct NumaNode(u8);

impl NumaNode {
    pub const MAX_NODES: usize = 8;

}
