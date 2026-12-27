// kernel/src/memory/heap/allocator/size_classes.rs
//
// Size classes for the hybrid heap allocator.
// Covers 1 byte up to 2 KiB (beyond -> large allocator).
// Layer 0 — no external dependencies except `spin`.

// ─────────────────────────────────────────────────────────────────────────────
// SIZE CLASSES
// ─────────────────────────────────────────────────────────────────────────────

/// Threshold in bytes above which the large allocator is used.
pub const HEAP_LARGE_THRESHOLD: usize = 2048;
