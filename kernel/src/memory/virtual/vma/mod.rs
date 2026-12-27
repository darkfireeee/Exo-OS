// kernel/src/memory/virtual/vma/mod.rs
//
// VMA module — virtual memory area management.
// Layer 0 — no external dependency except `spin`.

pub mod cow;
pub mod descriptor;
pub mod operations;
pub mod shared;
pub mod tree;

pub use cow::{mark_vma_cow};
pub use descriptor::{FilePage, FilePages, ProtectBy, ProtectError, VmaBacking, VmaDescriptor, VmaFlags};
pub use operations::find_gap;
pub use shared::SharedPages;
pub use tree::{VmaTree, MAX_VMAS_PER_PROCESS};
