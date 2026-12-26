// kernel/src/memory/integrity/mod.rs
//
// Integrity module — canary / guard pages / KASAN-lite.
//
// Init order:
//   1. canary::init()      — BSP canary
//   2. guard_pages::init() — BSP stack guard pages
//   3. sanitizer::init()   — KASAN enabled (shadow map already mapped)

pub mod canary;
pub mod guard_pages;

// Canary re-exports

// Guard pages re-exports
pub use guard_pages::{
    register_guard_region, unregister_guard_region, GuardRegionId, GuardRegionKind};

// Sanitizer re-exports
