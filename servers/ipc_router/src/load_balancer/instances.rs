//! Instances come, change and go.

use core::sync::atomic::Ordering;
use super::circuit::clear_circuit;
use super::kinds::{LoadStrategy, MAX_INSTANCES, MAX_POOLS, ServicePool};
use super::state::{POOLS, POOL_COUNT};

// ── Pool Management ──────────────────────────────────────────────────────────

/// Registers a new instance `(pid, endpoint)` in `service_id`'s pool (or updates its metadata).
pub fn register_instance_endpoint(
    service_id: u32,
    pid: u32,
    endpoint: u32,
    weight: u32,
    priority: u8,
) -> bool {
    if service_id == 0 || pid == 0 || endpoint == 0 {
        return false;
    }
    let now = crate::monotonic_ns();
    let mut pools = POOLS.lock();
    let pool_count = (POOL_COUNT.load(Ordering::Acquire) as usize).min(MAX_POOLS);

    let mut pool_idx = None;
    for i in 0..pool_count {
        if pools[i].active.load(Ordering::Acquire) != 0 && pools[i].service_id == service_id {
            pool_idx = Some(i);
            break;
        }
    }

    let pool_idx = match pool_idx {
        Some(idx) => idx,
        None => {
            if pool_count >= MAX_POOLS {
                return false;
            }
            let idx = pool_count;
            pools[idx].service_id = service_id;
            pools[idx].active.store(1, Ordering::Release);
            pools[idx].instance_count.store(0, Ordering::Release);
            pools[idx].round_robin_index.store(0, Ordering::Release);
            pools[idx]
                .strategy
                .store(LoadStrategy::RoundRobin as u8, Ordering::Release);
            POOL_COUNT.fetch_add(1, Ordering::Release);
            idx
        }
    };

    let pool = &mut pools[pool_idx];
    let count = (pool.instance_count.load(Ordering::Acquire) as usize).min(MAX_INSTANCES);

    for i in 0..count {
        if pool.instances[i].active.load(Ordering::Acquire) != 0 && pool.instances[i].pid == pid {
            pool.instances[i].endpoint = endpoint;
            pool.instances[i].weight = weight;
            pool.instances[i].priority = priority;
            pool.instances[i].is_alive.store(1, Ordering::Release);
            pool.instances[i]
                .last_heartbeat_ns
                .store(now, Ordering::Release);
            return true;
        }
    }

    if count >= MAX_INSTANCES {
        return false;
    }

    pool.instances[count].pid = pid;
    pool.instances[count].endpoint = endpoint;
    pool.instances[count].weight = weight;
    pool.instances[count].priority = priority;
    pool.instances[count].load_score.store(0, Ordering::Release);
    pool.instances[count].is_alive.store(1, Ordering::Release);
    pool.instances[count]
        .heartbeat_tracked
        .store(0, Ordering::Release);
    pool.instances[count]
        .last_heartbeat_ns
        .store(now, Ordering::Release);
    pool.instances[count]
        .pending_messages
        .store(0, Ordering::Release);
    pool.instances[count]
        .avg_latency_ns
        .store(0, Ordering::Release);
    pool.instances[count].error_rate.store(0, Ordering::Release);
    pool.instances[count].active.store(1, Ordering::Release);
    pool.instance_count.fetch_add(1, Ordering::Release);

    true
}

/// Registers a new instance in `service_id`'s pool with `endpoint = pid`.
pub fn register_instance(service_id: u32, pid: u32, weight: u32, priority: u8) -> bool {
    register_instance_endpoint(service_id, pid, pid, weight, priority)
}

fn compact_remove_from_pool(pool: &mut ServicePool, pid: u32) -> bool {
    let count = (pool.instance_count.load(Ordering::Acquire) as usize).min(MAX_INSTANCES);
    for j in 0..count {
        if pool.instances[j].active.load(Ordering::Acquire) != 0 && pool.instances[j].pid == pid {
            let last = count - 1;
            if j != last {
                pool.instances[j].pid = pool.instances[last].pid;
                pool.instances[j].endpoint = pool.instances[last].endpoint;
                pool.instances[j].load_score.store(
                    pool.instances[last].load_score.load(Ordering::Acquire),
                    Ordering::Release,
                );
                pool.instances[j].weight = pool.instances[last].weight;
                pool.instances[j].priority = pool.instances[last].priority;
                pool.instances[j].is_alive.store(
                    pool.instances[last].is_alive.load(Ordering::Acquire),
                    Ordering::Release,
                );
                pool.instances[j].heartbeat_tracked.store(
                    pool.instances[last].heartbeat_tracked.load(Ordering::Acquire),
                    Ordering::Release,
                );
                pool.instances[j].last_heartbeat_ns.store(
                    pool.instances[last].last_heartbeat_ns.load(Ordering::Acquire),
                    Ordering::Release,
                );
                pool.instances[j].pending_messages.store(
                    pool.instances[last].pending_messages.load(Ordering::Acquire),
                    Ordering::Release,
                );
                pool.instances[j].avg_latency_ns.store(
                    pool.instances[last].avg_latency_ns.load(Ordering::Acquire),
                    Ordering::Release,
                );
                pool.instances[j].error_rate.store(
                    pool.instances[last].error_rate.load(Ordering::Acquire),
                    Ordering::Release,
                );
                pool.instances[j].active.store(
                    pool.instances[last].active.load(Ordering::Acquire),
                    Ordering::Release,
                );
            }
            pool.instances[last].reset();
            pool.instance_count.fetch_sub(1, Ordering::Release);
            return true;
        }
    }
    false
}

/// Removes an instance from a specific pool with O(1) compaction.
pub fn unregister_instance(service_id: u32, pid: u32) -> bool {
    let mut pools = POOLS.lock();
    let pool_count = (POOL_COUNT.load(Ordering::Acquire) as usize).min(MAX_POOLS);
    for i in 0..pool_count {
        if pools[i].active.load(Ordering::Acquire) != 0 && pools[i].service_id == service_id {
            return compact_remove_from_pool(&mut pools[i], pid);
        }
    }
    false
}

/// Removes an exited `pid` from every pool and clears its circuit breaker state.
pub fn unregister_pid_from_all_pools(pid: u32) -> usize {
    if pid == 0 {
        return 0;
    }
    let mut removed = 0usize;
    {
        let mut pools = POOLS.lock();
        let pool_count = (POOL_COUNT.load(Ordering::Acquire) as usize).min(MAX_POOLS);
        for i in 0..pool_count {
            if pools[i].active.load(Ordering::Acquire) != 0
                && compact_remove_from_pool(&mut pools[i], pid)
            {
                removed += 1;
            }
        }
    }
    clear_circuit(pid);
    removed
}

/// Updates an instance's load metrics and refreshes its heartbeat timestamp at `now_ns`.
pub fn update_load_at(pid: u32, pending: u32, latency_ns: u64, now_ns: u64) {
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
                    .pending_messages
                    .store(pending, Ordering::Release);
                pools[i].instances[j]
                    .avg_latency_ns
                    .store(latency_ns, Ordering::Release);
                pools[i].instances[j]
                    .load_score
                    .store(pending, Ordering::Release);
                pools[i].instances[j]
                    .heartbeat_tracked
                    .store(1, Ordering::Release);
                pools[i].instances[j]
                    .last_heartbeat_ns
                    .store(now_ns, Ordering::Release);
                pools[i].instances[j].is_alive.store(1, Ordering::Release);
                return;
            }
        }
    }
}

/// Updates an instance's load and heartbeat using the monotonic clock.
pub fn update_load(pid: u32, pending: u32, latency_ns: u64) {
    update_load_at(pid, pending, latency_ns, crate::monotonic_ns());
}

/// Resets the round-robin index for `service_id`.
pub fn rebalance(service_id: u32) {
    let pools = POOLS.lock();
    let pool_count = (POOL_COUNT.load(Ordering::Acquire) as usize).min(MAX_POOLS);

    for i in 0..pool_count {
        if pools[i].active.load(Ordering::Acquire) != 0 && pools[i].service_id == service_id {
            pools[i].round_robin_index.store(0, Ordering::Release);
            return;
        }
    }
}
