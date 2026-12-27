//! An instance that fails gets nothing for a while.

use core::sync::atomic::Ordering;
use super::kinds::{
    CIRCUIT_FAILURE_THRESHOLD, CIRCUIT_HALF_OPEN_DURATION_NS, CIRCUIT_HALF_OPEN_SUCCESS_THRESHOLD,
    CIRCUIT_OPEN_DURATION_NS, CircuitState, HEARTBEAT_TIMEOUT_NS, MAX_INSTANCES, MAX_POOLS,
};
use super::state::{CIRCUITS, POOLS, POOL_COUNT};

// ── Circuit Breaker ──────────────────────────────────────────────────────────

/// Checks and advances the circuit breaker state for `pid` at monotonic time `now_ns`.
pub fn check_circuit_at(pid: u32, now_ns: u64) -> CircuitState {
    let circuits = CIRCUITS.lock();

    for circuit in circuits.iter() {
        if circuit.active.load(Ordering::Acquire) != 0 && circuit.pid == pid {
            let state = CircuitState::from_u8(circuit.state.load(Ordering::Acquire))
                .unwrap_or(CircuitState::Closed);

            match state {
                CircuitState::Open => {
                    let last = circuit.last_transition_ns.load(Ordering::Acquire);
                    if now_ns.saturating_sub(last) > CIRCUIT_OPEN_DURATION_NS {
                        circuit
                            .state
                            .store(CircuitState::HalfOpen as u8, Ordering::Release);
                        circuit.half_open_successes.store(0, Ordering::Release);
                        circuit.last_transition_ns.store(now_ns, Ordering::Release);
                        return CircuitState::HalfOpen;
                    }
                    return CircuitState::Open;
                }
                CircuitState::HalfOpen => {
                    let last = circuit.last_transition_ns.load(Ordering::Acquire);
                    if now_ns.saturating_sub(last) > CIRCUIT_HALF_OPEN_DURATION_NS {
                        circuit
                            .state
                            .store(CircuitState::Open as u8, Ordering::Release);
                        circuit.half_open_successes.store(0, Ordering::Release);
                        circuit.last_transition_ns.store(now_ns, Ordering::Release);
                        return CircuitState::Open;
                    }
                    return CircuitState::HalfOpen;
                }
                CircuitState::Closed => return CircuitState::Closed,
            }
        }
    }

    CircuitState::Closed
}

/// Checks the circuit breaker state for `pid` using the monotonic clock.
pub fn check_circuit(pid: u32) -> CircuitState {
    check_circuit_at(pid, crate::monotonic_ns())
}

/// Records a failure for `pid` at `now_ns`, creating or evicting an idle `Closed` slot if full.
pub fn record_failure_at(pid: u32, now_ns: u64) {
    if pid == 0 {
        return;
    }
    let mut circuits = CIRCUITS.lock();

    for circuit in circuits.iter() {
        if circuit.active.load(Ordering::Acquire) != 0 && circuit.pid == pid {
            let state = CircuitState::from_u8(circuit.state.load(Ordering::Acquire))
                .unwrap_or(CircuitState::Closed);

            match state {
                CircuitState::Closed => {
                    let failures = circuit
                        .failure_count
                        .fetch_add(1, Ordering::AcqRel)
                        .saturating_add(1);
                    if failures >= CIRCUIT_FAILURE_THRESHOLD {
                        circuit
                            .state
                            .store(CircuitState::Open as u8, Ordering::Release);
                        circuit.last_transition_ns.store(now_ns, Ordering::Release);
                    }
                }
                CircuitState::HalfOpen => {
                    circuit
                        .state
                        .store(CircuitState::Open as u8, Ordering::Release);
                    circuit.last_transition_ns.store(now_ns, Ordering::Release);
                    circuit.half_open_successes.store(0, Ordering::Release);
                }
                CircuitState::Open => {
                    circuit.last_transition_ns.store(now_ns, Ordering::Release);
                }
            }
            return;
        }
    }

    // Allocate a free slot; if full, recycle an idle healthy Closed circuit (failure_count == 0).
    let mut target_slot = None;
    let mut evict_slot = None;
    for (idx, circuit) in circuits.iter().enumerate() {
        if circuit.active.load(Ordering::Acquire) == 0 {
            target_slot = Some(idx);
            break;
        }
        if evict_slot.is_none()
            && circuit.state.load(Ordering::Acquire) == CircuitState::Closed as u8
            && circuit.failure_count.load(Ordering::Acquire) == 0
        {
            evict_slot = Some(idx);
        }
    }

    if let Some(idx) = target_slot.or(evict_slot) {
        let circuit = &mut circuits[idx];
        circuit.pid = pid;
        circuit.failure_count.store(1, Ordering::Release);
        circuit.last_transition_ns.store(now_ns, Ordering::Release);
        circuit
            .state
            .store(CircuitState::Closed as u8, Ordering::Release);
        circuit.half_open_successes.store(0, Ordering::Release);
        circuit.active.store(1, Ordering::Release);
    }
}

/// Records a failure for `pid` using the monotonic clock.
pub fn record_failure(pid: u32) {
    record_failure_at(pid, crate::monotonic_ns());
}

/// Records a success for `pid` (closes `HalfOpen` after `CIRCUIT_HALF_OPEN_SUCCESS_THRESHOLD`).
pub fn record_success(pid: u32) {
    if pid == 0 {
        return;
    }
    let circuits = CIRCUITS.lock();

    for circuit in circuits.iter() {
        if circuit.active.load(Ordering::Acquire) != 0 && circuit.pid == pid {
            let state = CircuitState::from_u8(circuit.state.load(Ordering::Acquire))
                .unwrap_or(CircuitState::Closed);

            match state {
                CircuitState::HalfOpen => {
                    let successes = circuit
                        .half_open_successes
                        .fetch_add(1, Ordering::AcqRel)
                        .saturating_add(1);
                    if successes >= CIRCUIT_HALF_OPEN_SUCCESS_THRESHOLD {
                        circuit
                            .state
                            .store(CircuitState::Closed as u8, Ordering::Release);
                        circuit.failure_count.store(0, Ordering::Release);
                        circuit.half_open_successes.store(0, Ordering::Release);
                    }
                }
                CircuitState::Closed => {
                    let current = circuit.failure_count.load(Ordering::Acquire);
                    if current > 0 {
                        circuit.failure_count.store(current - 1, Ordering::Release);
                    }
                }
                CircuitState::Open => {}
            }
            return;
        }
    }
}

/// Clears any circuit breaker entry belonging to an exited `pid`.
pub fn clear_circuit(pid: u32) {
    if pid == 0 {
        return;
    }
    let mut circuits = CIRCUITS.lock();
    for circuit in circuits.iter_mut() {
        if circuit.active.load(Ordering::Acquire) != 0 && circuit.pid == pid {
            circuit.pid = 0;
            circuit.failure_count.store(0, Ordering::Release);
            circuit.last_transition_ns.store(0, Ordering::Release);
            circuit
                .state
                .store(CircuitState::Closed as u8, Ordering::Release);
            circuit.half_open_successes.store(0, Ordering::Release);
            circuit.active.store(0, Ordering::Release);
            return;
        }
    }
}

/// Records a heartbeat for `pid` across any pool it belongs to, enabling expiration tracking.
pub fn record_heartbeat_at(pid: u32, now_ns: u64) {
    let pools = POOLS.lock();
    let pool_count = (POOL_COUNT.load(Ordering::Acquire) as usize).min(MAX_POOLS);
    for i in 0..pool_count {
        if pools[i].active.load(Ordering::Acquire) == 0 {
            continue;
        }
        let count = (pools[i].instance_count.load(Ordering::Acquire) as usize).min(MAX_INSTANCES);
        for j in 0..count {
            if pools[i].instances[j].active.load(Ordering::Acquire) != 0
                && pools[i].instances[j].pid == pid
            {
                pools[i].instances[j]
                    .heartbeat_tracked
                    .store(1, Ordering::Release);
                pools[i].instances[j]
                    .last_heartbeat_ns
                    .store(now_ns, Ordering::Release);
                pools[i].instances[j].is_alive.store(1, Ordering::Release);
            }
        }
    }
}

/// Records a heartbeat using the monotonic clock.
pub fn record_heartbeat(pid: u32) {
    record_heartbeat_at(pid, crate::monotonic_ns());
}

/// Checks whether `pid` is alive and within `HEARTBEAT_TIMEOUT_NS` at `now_ns`.
/// If a heartbeat-tracked instance has expired, marks `is_alive = 0`.
pub fn check_health_at(pid: u32, now_ns: u64) -> bool {
    let pools = POOLS.lock();
    let pool_count = (POOL_COUNT.load(Ordering::Acquire) as usize).min(MAX_POOLS);

    for i in 0..pool_count {
        if pools[i].active.load(Ordering::Acquire) == 0 {
            continue;
        }
        let count = (pools[i].instance_count.load(Ordering::Acquire) as usize).min(MAX_INSTANCES);
        for j in 0..count {
            if pools[i].instances[j].active.load(Ordering::Acquire) != 0
                && pools[i].instances[j].pid == pid
            {
                let last = pools[i].instances[j]
                    .last_heartbeat_ns
                    .load(Ordering::Acquire);
                let fresh = now_ns.saturating_sub(last) < HEARTBEAT_TIMEOUT_NS;
                if !fresh && pools[i].instances[j].heartbeat_tracked.load(Ordering::Acquire) != 0 {
                    pools[i].instances[j].is_alive.store(0, Ordering::Release);
                }
                return fresh && pools[i].instances[j].is_alive.load(Ordering::Acquire) != 0;
            }
        }
    }
    false
}

/// Checks an instance's health using the monotonic clock.
pub fn check_health(pid: u32) -> bool {
    check_health_at(pid, crate::monotonic_ns())
}

/// Sweeps all heartbeat-tracked instances at `now_ns`, marking expired ones `is_alive = 0`.
/// Returns the number of instances newly marked dead.
pub fn sweep_stale_instances_at(now_ns: u64) -> u32 {
    let mut expired = 0u32;
    let pools = POOLS.lock();
    let pool_count = (POOL_COUNT.load(Ordering::Acquire) as usize).min(MAX_POOLS);

    for i in 0..pool_count {
        if pools[i].active.load(Ordering::Acquire) == 0 {
            continue;
        }
        let count = (pools[i].instance_count.load(Ordering::Acquire) as usize).min(MAX_INSTANCES);
        for j in 0..count {
            let inst = &pools[i].instances[j];
            if inst.active.load(Ordering::Acquire) == 0
                || inst.is_alive.load(Ordering::Acquire) == 0
                || inst.heartbeat_tracked.load(Ordering::Acquire) == 0
            {
                continue;
            }
            let last = inst.last_heartbeat_ns.load(Ordering::Acquire);
            if now_ns.saturating_sub(last) >= HEARTBEAT_TIMEOUT_NS {
                inst.is_alive.store(0, Ordering::Release);
                expired += 1;
            }
        }
    }

    expired
}

/// Sweeps expired heartbeat-tracked instances using the monotonic clock.
pub fn sweep_stale_instances() -> u32 {
    sweep_stale_instances_at(crate::monotonic_ns())
}
