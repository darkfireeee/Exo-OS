// kernel/src/memory/heap/thread_local/cache.rs
//
// Per-CPU cache for small heap allocations.
// Each CPU maintains a magazine pair per size class.
// Alloc/free hot path is entirely lock-free.
//
// LAYER 0 — no external dependencies.

/// Maximum number of supported CPUs.
pub use crate::memory::core::constants::MAX_CPUS;

/// Compile-time assertion.
const _: () = assert!(
    MAX_CPUS == crate::memory::core::constants::MAX_CPUS,
    "heap cache MAX_CPUS doit correspondre à memory::core::constants::MAX_CPUS"
);

// ─────────────────────────────────────────────────────────────────────────────
// GLOBAL PER-CPU CACHE TABLE
// ─────────────────────────────────────────────────────────────────────────────

// SAFETY: Access to `caches[cpu_id]` is exclusive to cpu_id (no inter-CPU sharing).
