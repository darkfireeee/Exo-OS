// kernel/src/scheduler/smp/mod.rs

pub mod affinity;
pub mod placement;
pub mod topology;

pub use affinity::CpuSet;
pub use topology::{init as topology_init, nr_cpus};
