//! Which instance gets the next request.

use core::sync::atomic::Ordering;
use super::circuit::check_circuit_at;
use super::kinds::{
    CircuitState, LoadStrategy, MAX_INSTANCES, MAX_POOLS, ServiceInstance, ServicePool,
};
use super::state::{POOLS, POOL_COUNT, next_prng};

// ── Instance Selection ───────────────────────────────────────────────────────

/// Sets the selection strategy for an active service pool.
pub fn set_strategy(service_id: u32, strategy: LoadStrategy) -> bool {
    let pools = POOLS.lock();
    let pool_count = (POOL_COUNT.load(Ordering::Acquire) as usize).min(MAX_POOLS);
    for i in 0..pool_count {
        if pools[i].active.load(Ordering::Acquire) != 0 && pools[i].service_id == service_id {
            pools[i].strategy.store(strategy as u8, Ordering::Release);
            return true;
        }
    }
    false
}

/// Selects the best live, non-open-circuit instance `(pid, endpoint)` for `service_id` at `now_ns`.
pub fn select_instance_target_at(service_id: u32, now_ns: u64) -> Option<(u32, u32)> {
    let pools = POOLS.lock();
    let pool_count = (POOL_COUNT.load(Ordering::Acquire) as usize).min(MAX_POOLS);

    let mut pool_idx = None;
    for i in 0..pool_count {
        if pools[i].active.load(Ordering::Acquire) != 0 && pools[i].service_id == service_id {
            pool_idx = Some(i);
            break;
        }
    }
    let pool = &pools[pool_idx?];
    let count = (pool.instance_count.load(Ordering::Acquire) as usize).min(MAX_INSTANCES);
    if count == 0 {
        return None;
    }

    let strategy = LoadStrategy::from_u8(pool.strategy.load(Ordering::Acquire))
        .unwrap_or(LoadStrategy::RoundRobin);

    let selected_idx = match strategy {
        LoadStrategy::RoundRobin => select_round_robin(pool, count, now_ns),
        LoadStrategy::LeastLoaded => select_least_loaded(pool, count, now_ns),
        LoadStrategy::WeightedRandom => select_weighted_random(pool, count, now_ns),
        LoadStrategy::PriorityBased => select_priority_based(pool, count, now_ns),
    }?;
    let inst = &pool.instances[selected_idx];
    let ep = if inst.endpoint != 0 { inst.endpoint } else { inst.pid };
    Some((inst.pid, ep))
}

/// Selects the best `(pid, endpoint)` target using the monotonic clock.
pub fn select_instance_target(service_id: u32) -> Option<(u32, u32)> {
    select_instance_target_at(service_id, crate::monotonic_ns())
}

/// Selects the best live, non-open-circuit instance PID for `service_id` at `now_ns`.
pub fn select_instance_at(service_id: u32, now_ns: u64) -> Option<u32> {
    select_instance_target_at(service_id, now_ns).map(|(pid, _)| pid)
}

/// Selects the best instance PID using the monotonic clock.
pub fn select_instance(service_id: u32) -> Option<u32> {
    select_instance_at(service_id, crate::monotonic_ns())
}

#[inline]
fn instance_circuit_state(inst: &ServiceInstance, now_ns: u64) -> Option<CircuitState> {
    if inst.active.load(Ordering::Acquire) == 0 || inst.is_alive.load(Ordering::Acquire) == 0 {
        return None;
    }
    let state = check_circuit_at(inst.pid, now_ns);
    if state == CircuitState::Open {
        None
    } else {
        Some(state)
    }
}

/// Round-Robin selection preferring `Closed` circuits before `HalfOpen` trial circuits.
/// Evaluates `check_circuit_at` exactly once per instance to avoid double transitions.
fn select_round_robin(pool: &ServicePool, count: usize, now_ns: u64) -> Option<usize> {
    let start = pool.round_robin_index.fetch_add(1, Ordering::AcqRel) as usize;
    let mut half_open_fallback: Option<usize> = None;

    for offset in 0..count {
        let idx = (start + offset) % count;
        let inst = &pool.instances[idx];
        match instance_circuit_state(inst, now_ns) {
            Some(CircuitState::Closed) => return Some(idx),
            Some(CircuitState::HalfOpen) => {
                if half_open_fallback.is_none() {
                    half_open_fallback = Some(idx);
                }
            }
            Some(CircuitState::Open) | None => {}
        }
    }

    half_open_fallback
}

/// Least-Loaded selection (handles `pending_messages == u32::MAX` properly).
fn select_least_loaded(pool: &ServicePool, count: usize, now_ns: u64) -> Option<usize> {
    let mut best_idx: Option<usize> = None;
    let mut best_load = u32::MAX;

    for idx in 0..count {
        let inst = &pool.instances[idx];
        if instance_circuit_state(inst, now_ns).is_none() {
            continue;
        }
        let load = inst.pending_messages.load(Ordering::Acquire);
        if best_idx.is_none() || load < best_load {
            best_load = load;
            best_idx = Some(idx);
        }
    }

    best_idx
}

/// Weighted-Random selection with full 64-bit PRNG mixing and zero-weight fallback.
fn select_weighted_random(pool: &ServicePool, count: usize, now_ns: u64) -> Option<usize> {
    let mut total_weight: u64 = 0;
    let mut weights = [0u64; MAX_INSTANCES];
    let mut eligible = [false; MAX_INSTANCES];
    let mut eligible_count = 0usize;

    for idx in 0..count {
        let inst = &pool.instances[idx];
        if instance_circuit_state(inst, now_ns).is_some() {
            eligible[idx] = true;
            eligible_count += 1;
            let w = inst.weight as u64;
            weights[idx] = w;
            total_weight = total_weight.saturating_add(w);
        }
    }

    if eligible_count == 0 {
        return None;
    }

    // If all selectable instances have weight 0, fall back to uniform weight 1.
    if total_weight == 0 {
        for idx in 0..count {
            if eligible[idx] {
                weights[idx] = 1;
                total_weight += 1;
            }
        }
    }

    let threshold = next_prng(now_ns) % total_weight;
    let mut cumulative: u64 = 0;
    for idx in 0..count {
        cumulative = cumulative.saturating_add(weights[idx]);
        if weights[idx] > 0 && cumulative > threshold {
            return Some(idx);
        }
    }

    for idx in (0..count).rev() {
        if eligible[idx] {
            return Some(idx);
        }
    }
    None
}

/// Priority-Based selection (handles `priority == 0` properly).
fn select_priority_based(pool: &ServicePool, count: usize, now_ns: u64) -> Option<usize> {
    let mut best_idx: Option<usize> = None;
    let mut best_priority: u8 = 0;

    for idx in 0..count {
        let inst = &pool.instances[idx];
        if instance_circuit_state(inst, now_ns).is_none() {
            continue;
        }
        if best_idx.is_none() || inst.priority > best_priority {
            best_priority = inst.priority;
            best_idx = Some(idx);
        }
    }

    best_idx
}
