//! # memory/utils/futex_table.rs — Canonical Futex Facade (`DOC3 RULE SCHED-03`)
//!
//! Preserves the canonical `memory::utils::futex_table` module path while
//! delegating implementation to `memory::utils::futex::{bucket_table, wait_wake, syscall_ops}`.

pub use super::futex::{
    init_futex_seed, register_sleep_hook,
    register_tid_hook, register_wake_hook, sys_futex_with_timeout,
    wake_clear_child_tid, FutexWaiter, FUTEX_STATS};
