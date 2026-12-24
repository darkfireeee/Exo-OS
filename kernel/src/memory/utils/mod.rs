// kernel/src/memory/utils/mod.rs
//
// Utils module — futex table (UNIQUE), shrinker.

mod futex;
pub mod futex_table;
pub mod shrinker;

// Re-exports futex_table
pub use futex_table::{
    futex_cancel, futex_requeue, futex_wait, futex_wake, futex_wake_n, FutexBucket, FutexHashTable,
    FutexStats, FutexWaitResult, FutexWaiter, WakeFn, FUTEX_STATS, FUTEX_TABLE,
};

// Re-exports shrinker
pub use shrinker::{
    register_shrinker, run_shrinkers, shrink_all, unregister_shrinker, ShrinkerEntry, ShrinkerFn,
    ShrinkerId, ShrinkerStats, MAX_SHRINKERS, SHRINKER_STATS,
};

/// Initializes all memory utilities.
pub fn init() {
    futex_table::init();
    shrinker::init();
}
