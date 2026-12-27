// kernel/src/scheduler/core/runqueue
//
// ═══════════════════════════════════════════════════════════════════════════════
// Per-CPU RUN QUEUE — 3 queues (RT / Normal / Idle) (Exo-OS Scheduler · Layer 1)
// ═══════════════════════════════════════════════════════════════════════════════
//
// Architecture:
//   • RT queue:     100-bit bitmap (levels 0–99), O(1) via bit-scan
//   • Normal queue: CFS min-heap (red-black tree simulated by in-place sorted
//                   array)
//   • Idle queue:   single thread (the per-CPU idle_thread)
//
// RULES:
//   • NO-ALLOC after boot: every queue has room for all the threads the system
//     may have (`max_threads`), so that adding a thread never fails: a thread
//     that does not fit would be lost for ever
//   • Run queue is protected by an IRQ-safe spinlock (IrqGuard)
//   • Instrumentation: atomic counters for pick_next latency tracking
//
// LOCK ORDERING (regle_bonus.md): Memory locks -> Scheduler locks
// ═══════════════════════════════════════════════════════════════════════════════

mod access;
mod fair;
mod queue;
mod real_time;
mod stats;
#[cfg(test)]
mod tests;

pub use access::{RunQueueGuard, init_percpu, max_threads, run_queue};
pub use fair::{CFS_MIN_GRANULARITY_US, CFS_TARGET_LATENCY_MS};
pub use queue::PerCpuRunQueue;
pub use real_time::RT_LEVELS;
pub use stats::RunQueueStats;
