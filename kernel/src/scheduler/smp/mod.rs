// kernel/src/scheduler/smp/mod.rs

pub mod affinity;
pub mod placement;
pub mod topology;

pub use affinity::{cpu_allowed, sanitize_affinity, CpuMask, CpuSet};
pub use topology::{cpu_node, init as topology_init, nr_cpus, numa_distance, same_node};
