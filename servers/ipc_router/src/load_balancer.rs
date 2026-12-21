//! # load_balancer — IPC Load Balancing & Circuit Breaker (`ipc_router` PID 2)
//!
//! Load-balancing pools for multi-instance services supporting Round-Robin,
//! Least-Loaded, Weighted-Random, and Priority-Based selection, paired with
//! per-instance Circuit Breakers and monotonic heartbeat expiration.
//!
//! ## Rules
//! - NS-01: only `core::sync::atomic` + `spin`
//! - IPC-02: zero heap allocation (`no Vec/String/Box`)

use core::sync::atomic::{AtomicU32, AtomicU64, AtomicU8, Ordering};

// ── Constants ────────────────────────────────────────────────────────────────

/// Maximum number of instances per service pool.
pub const MAX_INSTANCES: usize = 16;

/// Maximum number of service pools (covers all 18 canonical services + dynamic pools).
pub const MAX_POOLS: usize = 32;

/// Maximum number of tracked circuit breakers.
pub const MAX_CIRCUITS: usize = 64;

/// Consecutive failure threshold to open a circuit breaker.
pub const CIRCUIT_FAILURE_THRESHOLD: u32 = 5;

/// Successes required in `HalfOpen` state to close a circuit breaker.
pub const CIRCUIT_HALF_OPEN_SUCCESS_THRESHOLD: u32 = 3;

/// Open circuit breaker cooldown in monotonic nanoseconds (30 seconds).
pub const CIRCUIT_OPEN_DURATION_NS: u64 = 30_000_000_000;

/// Half-open trial window in monotonic nanoseconds (5 seconds).
pub const CIRCUIT_HALF_OPEN_DURATION_NS: u64 = 5_000_000_000;

/// Heartbeat expiration threshold in monotonic nanoseconds (5 seconds).
pub const HEARTBEAT_TIMEOUT_NS: u64 = 5_000_000_000;

// ── Load-Balancing Strategies ────────────────────────────────────────────────

/// Instance selection strategy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum LoadStrategy {
    /// Sequential round-robin.
    RoundRobin = 0,
    /// Instance with the lowest pending message load.
    LeastLoaded = 1,
    /// Weight-proportional pseudo-random selection.
    WeightedRandom = 2,
    /// Instance with the highest priority.
    PriorityBased = 3,
}

impl LoadStrategy {
    pub const fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::RoundRobin),
            1 => Some(Self::LeastLoaded),
            2 => Some(Self::WeightedRandom),
            3 => Some(Self::PriorityBased),
            _ => None,
        }
    }
}

// ── Circuit Breaker State ────────────────────────────────────────────────────

/// State of a per-instance circuit breaker.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum CircuitState {
    /// Circuit closed: all traffic passes.
    Closed = 0,
    /// Circuit open: all traffic is rejected until cooldown elapses.
    Open = 1,
    /// Circuit half-open: trial traffic allowed to test recovery.
    HalfOpen = 2,
}

impl CircuitState {
    pub const fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::Closed),
            1 => Some(Self::Open),
            2 => Some(Self::HalfOpen),
            _ => None,
        }
    }
}

// ── Service Instance ─────────────────────────────────────────────────────────

#[repr(C)]
struct ServiceInstance {
    pid: u32,
    endpoint: u32,
    load_score: AtomicU32,
    weight: u32,
    priority: u8,
    is_alive: AtomicU8,
    heartbeat_tracked: AtomicU8,
    last_heartbeat_ns: AtomicU64,
    pending_messages: AtomicU32,
    avg_latency_ns: AtomicU64,
    error_rate: AtomicU32,
    active: AtomicU8,
}

impl ServiceInstance {
    const fn new() -> Self {
        Self {
            pid: 0,
            endpoint: 0,
            load_score: AtomicU32::new(0),
            weight: 100,
            priority: 5,
            is_alive: AtomicU8::new(0),
            heartbeat_tracked: AtomicU8::new(0),
            last_heartbeat_ns: AtomicU64::new(0),
            pending_messages: AtomicU32::new(0),
            avg_latency_ns: AtomicU64::new(0),
            error_rate: AtomicU32::new(0),
            active: AtomicU8::new(0),
        }
    }

    fn reset(&mut self) {
        self.pid = 0;
        self.endpoint = 0;
        self.load_score.store(0, Ordering::Release);
        self.weight = 100;
        self.priority = 5;
        self.is_alive.store(0, Ordering::Release);
        self.heartbeat_tracked.store(0, Ordering::Release);
        self.last_heartbeat_ns.store(0, Ordering::Release);
        self.pending_messages.store(0, Ordering::Release);
        self.avg_latency_ns.store(0, Ordering::Release);
        self.error_rate.store(0, Ordering::Release);
        self.active.store(0, Ordering::Release);
    }
}

// ── Service Pool ─────────────────────────────────────────────────────────────

#[repr(C)]
struct ServicePool {
    service_id: u32,
    instances: [ServiceInstance; MAX_INSTANCES],
    instance_count: AtomicU32,
    round_robin_index: AtomicU32,
    strategy: AtomicU8,
    active: AtomicU8,
}

impl ServicePool {
    const fn new() -> Self {
        const INST: ServiceInstance = ServiceInstance::new();
        Self {
            service_id: 0,
            instances: [INST; MAX_INSTANCES],
            instance_count: AtomicU32::new(0),
            round_robin_index: AtomicU32::new(0),
            strategy: AtomicU8::new(LoadStrategy::RoundRobin as u8),
            active: AtomicU8::new(0),
        }
    }
}

// ── Circuit Breaker ──────────────────────────────────────────────────────────

#[repr(C)]
struct CircuitBreaker {
    pid: u32,
    failure_count: AtomicU32,
    last_transition_ns: AtomicU64,
    state: AtomicU8,
    half_open_successes: AtomicU32,
    active: AtomicU8,
}

impl CircuitBreaker {
    const fn new() -> Self {
        Self {
            pid: 0,
            failure_count: AtomicU32::new(0),
            last_transition_ns: AtomicU64::new(0),
            state: AtomicU8::new(CircuitState::Closed as u8),
            half_open_successes: AtomicU32::new(0),
            active: AtomicU8::new(0),
        }
    }
}

// ── Static Storage ───────────────────────────────────────────────────────────

static POOLS: spin::Mutex<[ServicePool; MAX_POOLS]> = spin::Mutex::new({
    const P: ServicePool = ServicePool::new();
    [P; MAX_POOLS]
});

static POOL_COUNT: AtomicU32 = AtomicU32::new(0);

static CIRCUITS: spin::Mutex<[CircuitBreaker; MAX_CIRCUITS]> = spin::Mutex::new({
    const C: CircuitBreaker = CircuitBreaker::new();
    [C; MAX_CIRCUITS]
});

static RNG_STATE: AtomicU64 = AtomicU64::new(0x9E37_79B9_7F4A_7C15);

#[inline]
fn next_prng(entropy_ns: u64) -> u64 {
    let prev = RNG_STATE.fetch_add(0x9E37_79B9_7F4A_7C15, Ordering::Relaxed);
    // SplitMix64 mixing step (full 64-bit output).
    let mut z = prev ^ entropy_ns;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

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

/// Initializes / resets all load balancer pools and circuit breakers.
pub fn load_balancer_init() {
    {
        let mut pools = POOLS.lock();
        for pool in pools.iter_mut() {
            pool.service_id = 0;
            pool.instance_count.store(0, Ordering::Release);
            pool.round_robin_index.store(0, Ordering::Release);
            pool.strategy
                .store(LoadStrategy::RoundRobin as u8, Ordering::Release);
            pool.active.store(0, Ordering::Release);
            for inst in pool.instances.iter_mut() {
                inst.reset();
            }
        }
        POOL_COUNT.store(0, Ordering::Release);
    }
    {
        let mut circuits = CIRCUITS.lock();
        for circuit in circuits.iter_mut() {
            circuit.pid = 0;
            circuit.failure_count.store(0, Ordering::Release);
            circuit.last_transition_ns.store(0, Ordering::Release);
            circuit
                .state
                .store(CircuitState::Closed as u8, Ordering::Release);
            circuit.half_open_successes.store(0, Ordering::Release);
            circuit.active.store(0, Ordering::Release);
        }
    }
}
