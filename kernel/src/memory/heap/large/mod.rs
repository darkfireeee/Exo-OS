// kernel/src/memory/heap/large/mod.rs
//
// "large" module: allocations > 2048 bytes. `page` for those that fit in one page,
// `vmalloc` for the others.

pub(crate) mod page;
pub mod vmalloc;

pub use vmalloc::{kalloc, kalloc_usable_size, kfree, krealloc, VMALLOC_STATS};
