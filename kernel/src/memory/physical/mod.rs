// kernel/src/memory/physical/mod.rs
//
// Physical module — physical memory management.
// Layer 0 — no external dependencies except `spin`.

pub mod allocator;
pub mod frame;
pub mod stats;

// ─────────────────────────────────────────────────────────────────────────────
// RE-EXPORTS
// ─────────────────────────────────────────────────────────────────────────────

// Frames

// Zones

// Allocators
pub use allocator::{
    alloc_page, alloc_pages, free_page, free_pages, BUDDY,
};
