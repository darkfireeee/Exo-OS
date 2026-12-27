//! # load_balancer — IPC Load Balancing & Circuit Breaker (`ipc_router` PID 2)
//!
//! Load-balancing pools for multi-instance services supporting Round-Robin,
//! Least-Loaded, Weighted-Random, and Priority-Based selection, paired with
//! per-instance Circuit Breakers and monotonic heartbeat expiration.
//!
//! ## Rules
//! - NS-01: only `core::sync::atomic` + `spin`
//! - IPC-02: zero heap allocation (`no Vec/String/Box`)

mod circuit;
mod instances;
mod kinds;
mod select;
mod state;

pub use circuit::{
    check_circuit, check_circuit_at, check_health, check_health_at, clear_circuit, record_failure,
    record_failure_at, record_heartbeat, record_heartbeat_at, record_success, sweep_stale_instances,
    sweep_stale_instances_at,
};
pub use instances::{
    rebalance, register_instance, register_instance_endpoint, unregister_instance,
    unregister_pid_from_all_pools, update_load, update_load_at,
};
pub use kinds::{
    CIRCUIT_FAILURE_THRESHOLD, CIRCUIT_HALF_OPEN_DURATION_NS, CIRCUIT_HALF_OPEN_SUCCESS_THRESHOLD,
    CIRCUIT_OPEN_DURATION_NS, CircuitState, HEARTBEAT_TIMEOUT_NS, LoadStrategy, MAX_CIRCUITS,
    MAX_INSTANCES, MAX_POOLS,
};
pub use select::{
    select_instance, select_instance_at, select_instance_target, select_instance_target_at,
    set_strategy,
};
pub use state::load_balancer_init;
