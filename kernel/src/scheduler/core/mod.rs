// kernel/src/scheduler/core/mod.rs
//
// Scheduler core module — re-exports all public APIs.

pub mod boot_idle;
pub mod pick_next;
pub mod preempt;
pub mod runqueue;
pub mod switch;
pub mod task;

pub use boot_idle::{bind_boot_idle_threads, publish_current_boot_idle};
pub use runqueue::max_threads;
