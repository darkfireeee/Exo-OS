mod calls;
mod ops;
mod regions;
mod service;
mod shared;

pub use ops::{KernelMemoryOps, MemoryOps, PAGE_SIZE};
pub use regions::{MAX_SHM_ATTACHMENTS, MemoryStats, RegionKind, RegionSnapshot};
pub use service::{MAX_REGIONS, MemoryService};
