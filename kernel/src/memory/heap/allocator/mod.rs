// kernel/src/memory/heap/allocator/mod.rs
//
// Heap allocator module — SLUB + large + global allocator dispatch.
// Layer 0 — no external dependencies except `spin`.

pub mod global;
pub mod hybrid;
pub mod last;
pub mod size_classes;

pub use hybrid::is_heap_ready;
