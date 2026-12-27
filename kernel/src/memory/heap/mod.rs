// kernel/src/memory/heap/mod.rs
//
// Heap module: complete kernel allocator.
//
// Architecture:
//   allocator/
//     size_classes  — size classes 8->2048 bytes
//     hybrid        — dispatch SLUB (<=2048) or vmalloc (>2048)
//     global        — #[global_allocator] wrapping hybrid
//   large/
//     vmalloc       — vmalloc allocator for large allocations

pub mod allocator;
pub mod large;

// ─────────────────────────────────────────────────────────────────────────────
// PUBLIC RE-EXPORTS
// ─────────────────────────────────────────────────────────────────────────────

pub use allocator::is_heap_ready;
