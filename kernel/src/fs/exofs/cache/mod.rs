//! mod.rs — ExoFS cache subsystem wiring facade (`no_std`).

pub mod blob_cache;
pub mod cache_eviction;
pub mod cache_stats;

pub use blob_cache::BLOB_CACHE;
