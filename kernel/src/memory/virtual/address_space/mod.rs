// kernel/src/memory/virtual/address_space/mod.rs
//
// address_space module — kernel and user address spaces.
// Layer 0 — no external dependencies except `spin`.

pub mod fork_impl;
pub mod kernel;
pub mod mapper;
pub mod tlb;
pub mod user;

pub use kernel::{KernelAddressSpace, KERNEL_AS};
pub use mapper::Mapper;
pub use tlb::{
    flush_all, flush_all_including_global, flush_range, flush_single, register_tlb_ipi_sender,
    note_root, shootdown, shootdown_sync, shootdown_user, TlbFlushType, TlbShootdownQueue, TlbStats, TLB_QUEUE, TLB_STATS,
};
pub use user::{UserAddressSpace, UserAsStats, USER_MMAP_BASE, USER_STACK_SIZE};
