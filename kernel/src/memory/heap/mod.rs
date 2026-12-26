// kernel/src/memory/heap/mod.rs
//
// Heap module: complete kernel allocator.
//
// Architecture:
//   allocator/
//     size_classes  — size classes 8->2048 bytes
//     hybrid        — dispatch SLUB (<=2048) or vmalloc (>2048)
//     global        — #[global_allocator] wrapping hybrid
//   thread_local/
//     magazine      — per-CPU magazine pair
//     cache         — per-CPU cache (lock-free hot path)
//     drain         — cache drain upon ctx switch or memory pressure
//   large/
//     vmalloc       — vmalloc allocator for large allocations

pub mod allocator;
pub mod large;
pub mod thread_local;

// ─────────────────────────────────────────────────────────────────────────────
// PUBLIC RE-EXPORTS
// ─────────────────────────────────────────────────────────────────────────────

pub use allocator::is_heap_ready;
