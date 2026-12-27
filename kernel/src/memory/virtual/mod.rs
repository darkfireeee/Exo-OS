// kernel/src/memory/virtual/mod.rs
//
// virtual module — virtual memory management.
// Layer 0 — no external dependencies except `spin`.

pub mod address_space;
pub mod fault;
pub mod mmap;
pub mod page_table;
pub mod vma;

pub use address_space::{
    flush_all, shootdown_user, TlbFlushType, UserAddressSpace,
};

pub use vma::{
    VmaBacking, VmaDescriptor, VmaFlags,
};

pub use fault::{
    handle_page_fault, FaultAllocator, FaultCause, FaultContext, FaultResult,
};
