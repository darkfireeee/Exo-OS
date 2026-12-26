// ipc/sync/mod.rs — IPC synchronization module for Exo-OS
//
// This module groups all IPC synchronization primitives:
// - futex        : IPC futex table (atomic wait/wake/requeue)
// - wait_queue   : IPC wait queue with timeout and wakeup policy
// - event        : binary event (auto-reset/manual-reset) and lightweight semaphore
// - barrier      : cyclic N-thread barrier
// - rendezvous   : N-way rendezvous and bilateral symmetric exchange

pub mod sched_hooks;

/// Default bounded IPC wait budget used by audit-facing synchronization APIs.
pub const IPC_TIMEOUT_DEFAULT_NS: u64 = 1_000_000;
/// Maximum bounded IPC wait budget for the IPC synchronization layer.
pub const IPC_TIMEOUT_MAX_NS: u64 = 10_000_000;

const _: () = assert!(
    IPC_TIMEOUT_DEFAULT_NS <= IPC_TIMEOUT_MAX_NS,
    "IPC default timeout exceeds its bounded maximum"
);

// Re-exports: futex

// Re-exports: wait_queue

// Re-exports: event

// Re-exports: barrier

// Re-exports: rendezvous

// Re-exports: sched_hooks
