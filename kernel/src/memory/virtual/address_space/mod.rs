// kernel/src/memory/virtual/address_space/mod.rs
//
// address_space module — kernel and user address spaces.
// Layer 0 — no external dependencies except `spin`.

pub mod fork_impl;
pub mod kernel;
pub mod tlb;
pub mod user;

pub use kernel::{has_the_kernel, KERNEL_AS};
pub use tlb::{
    flush_all,
    note_root, shootdown_user, TlbFlushType};

pub use user::{random_slide, UserAddressSpace, USER_MMAP_BASE};
