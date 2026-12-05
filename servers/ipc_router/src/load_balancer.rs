//! # load_balancer — IPC Load Balancing (ipc_router PID 2)
//!
//! Load-balancing system for multi-instance services.
//! Supports Round-Robin, LeastLoaded, WeightedRandom, and PriorityBased.
//! Includes a Circuit Breaker to avoid failing instances.
//!
//! ## Rules
//! - NS-01: only core::sync::atomic + spin
//! - IPC-02: no Vec/String/Box

use core::sync::atomic::{AtomicU32, AtomicU64, AtomicU8, Ordering};

// ── Constants ────────────────────────────────────────────────────────────────

/// Maximum number of instances per service.
const MAX_INSTANCES: usize = 16;

/// Maximum number of service pools.
const MAX_POOLS: usize = 10;

/// Maximum number of circuit breakers.
const MAX_CIRCUITS: usize = 16;

/// Failure threshold to open a circuit breaker.
const CIRCUIT_FAILURE_THRESHOLD: u32 = 5;

/// Open circuit breaker duration (in TSC cycles, ~30 seconds).
const CIRCUIT_OPEN_DURATION_TSC: u64 = 90_000_000_000;

/// Half-open duration (in TSC cycles, ~5 seconds).
const CIRCUIT_HALF_OPEN_DURATION_TSC: u64 = 15_000_000_000;

/// Heartbeat timeout (in TSC cycles, ~5 seconds).
const HEARTBEAT_TIMEOUT_TSC: u64 = 15_000_000_000;

// ── Load-Balancing Strategies ────────────────────────────────────────────────

/// Instance selection strategy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum LoadStrategy {
    /// Sequential round-robin.
    RoundRobin = 0,
    /// Instance with the lowest load.
    LeastLoaded = 1,
    /// Weight-proportional random selection.
    WeightedRandom = 2,
    /// Based on instance priority.
    PriorityBased = 3,
}

impl LoadStrategy {
    pub fn from_u8(v: u8) -> Option<Self> {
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

/// State of a circuit breaker.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum CircuitState {
    /// Circuit closed: all traffic passes.
    Closed = 0,
    /// Circuit open: all traffic is rejected.
    Open = 1,
    /// Circuit half-open: trial requests are allowed.
    HalfOpen = 2,
}

impl CircuitState {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::Closed),
            1 => Some(Self::Open),
            2 => Some(Self::HalfOpen),
            _ => None,
        }
    }
}

// ── Service Instance ─────────────────────────────────────────────────────────

/// Represents an instance of a service.
#[repr(C)]
struct ServiceInstance {
    /// Instance PID.
    pid: u32,
    /// Load score (lower = less loaded).
    load_score: AtomicU32,
    /// Selection weight (higher = more traffic).
    weight: u32,
    /// Priority (higher = preferred).
    priority: u8,
    /// Whether the instance is alive.
    is_alive: AtomicU8,
    /// TSC of the last heartbeat.
    last_heartbeat_tsc: AtomicU64,
    /// Pending messages.
    pending_messages: AtomicU32,
    /// Average latency (in TSC cycles).
    avg_latency: AtomicU64,
    /// Error rate (percentage × 100).
    error_rate: AtomicU32,
    /// Active flag within the pool.
    active: AtomicU8,
}

impl ServiceInstance {
    const fn new() -> Self {
        Self {
            pid: 0,
            load_score: AtomicU32::new(0),
            weight: 100,
            priority: 5,
            is_alive: AtomicU8::new(0),
            last_heartbeat_tsc: AtomicU64::new(0),
            pending_messages: AtomicU32::new(0),
            avg_latency: AtomicU64::new(0),
            error_rate: AtomicU32::new(0),
            active: AtomicU8::new(0),
        }
    }
}

// ── Service Pool ─────────────────────────────────────────────────────────────

/// Instance pool for a service.
#[repr(C)]
struct ServicePool {
    /// Service ID.
    service_id: u32,
    /// Pool instances.
    instances: [ServiceInstance; MAX_INSTANCES],
    /// Instance count.
    instance_count: AtomicU32,
    /// Round-robin index.
    round_robin_index: AtomicU32,
    /// Selection strategy.
    strategy: AtomicU8,
    /// Active flag.
    active: AtomicU8,
}

impl ServicePool {
    const fn new() -> Self {
        Self {
            service_id: 0,
            instances: [
                ServiceInstance::new(), ServiceInstance::new(), ServiceInstance::new(), ServiceInstance::new(),
                ServiceInstance::new(), ServiceInstance::new(), ServiceInstance::new(), ServiceInstance::new(),
                ServiceInstance::new(), ServiceInstance::new(), ServiceInstance::new(), ServiceInstance::new(),
                ServiceInstance::new(), ServiceInstance::new(), ServiceInstance::new(), ServiceInstance::new(),
            ],
            instance_count: AtomicU32::new(0),
            round_robin_index: AtomicU32::new(0),
            strategy: AtomicU8::new(LoadStrategy::RoundRobin as u8),
            active: AtomicU8::new(0),
        }
    }
}

// ── Circuit Breaker ──────────────────────────────────────────────────────────

/// Circuit breaker for an instance.
#[repr(C)]
struct CircuitBreaker {
    /// Instance PID.
    pid: u32,
    /// Consecutive failure count.
    failure_count: AtomicU32,
    /// TSC of the last failure.
    last_failure_tsc: AtomicU64,
    /// Circuit state.
    state: AtomicU8,
    /// Success count in half-open state.
    half_open_successes: AtomicU32,
    /// Active flag.
    active: AtomicU8,
}

impl CircuitBreaker {
    const fn new() -> Self {
        Self {
            pid: 0,
            failure_count: AtomicU32::new(0),
            last_failure_tsc: AtomicU64::new(0),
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

// ── TSC Read ─────────────────────────────────────────────────────────────────

#[inline(always)]
fn read_tsc() -> u64 {
    let lo: u32;
    let hi: u32;
    unsafe {
        core::arch::asm!(
            "rdtsc",
            out("eax") lo,
            out("edx") hi,
            options(nostack, nomem),
        );
    }
    ((hi as u64) << 32) | lo as u64
}

// ── Instance Selection ───────────────────────────────────────────────────────

/// Selects the best instance according to the configured strategy.
pub fn select_instance(service_id: u32) -> Option<u32> {
    let pools = POOLS.lock();
    let pool_count = POOL_COUNT.load(Ordering::Acquire) as usize;

    // Find the pool for this service
    let pool_idx = {
        let mut found = None;
        for i in 0..pool_count.min(MAX_POOLS) {
            if pools[i].active.load(Ordering::Acquire) != 0 && pools[i].service_id == service_id {
                found = Some(i);
                break;
            }
        }
        found
    };

    let pool_idx = match pool_idx {
        Some(idx) => idx,
        None => return None,
    };

    let pool = &pools[pool_idx];
    let count = pool.instance_count.load(Ordering::Acquire) as usize;
    if count == 0 {
        return None;
    }

    let strategy = LoadStrategy::from_u8(pool.strategy.load(Ordering::Acquire))
        .unwrap_or(LoadStrategy::RoundRobin);

    match strategy {
        LoadStrategy::RoundRobin => select_round_robin(pool, count),
        LoadStrategy::LeastLoaded => select_least_loaded(pool, count),
        LoadStrategy::WeightedRandom => select_weighted_random(pool, count),
        LoadStrategy::PriorityBased => select_priority_based(pool, count),
    }
}

#[inline]
fn instance_selectable(inst: &ServiceInstance) -> bool {
    inst.active.load(Ordering::Acquire) != 0
        && inst.is_alive.load(Ordering::Acquire) != 0
        && check_circuit(inst.pid) != CircuitState::Open
}

/// Round-Robin selection: cycles across instances.
fn select_round_robin(pool: &ServicePool, count: usize) -> Option<u32> {
    let start = pool.round_robin_index.fetch_add(1, Ordering::AcqRel) as usize;

    for offset in 0..count {
        let idx = (start + offset) % count;
        let inst = &pool.instances[idx];
        if inst.active.load(Ordering::Acquire) != 0
            && inst.is_alive.load(Ordering::Acquire) != 0
            && check_circuit(inst.pid) == CircuitState::Closed
        {
            return Some(inst.pid);
        }
    }

    // Fallback: live instance in half-open state (never CircuitState::Open).
    for offset in 0..count {
        let idx = (start + offset) % count;
        let inst = &pool.instances[idx];
        if instance_selectable(inst) {
            return Some(inst.pid);
        }
    }

    None
}

/// Least-Loaded selection: instance with the fewest pending messages.
fn select_least_loaded(pool: &ServicePool, count: usize) -> Option<u32> {
    let mut best_idx: Option<usize> = None;
    let mut best_load = u32::MAX;

    for idx in 0..count {
        let inst = &pool.instances[idx];
        if !instance_selectable(inst) {
            continue;
        }

        let load = inst.pending_messages.load(Ordering::Acquire);
        if load < best_load {
            best_load = load;
            best_idx = Some(idx);
        }
    }

    best_idx.map(|idx| pool.instances[idx].pid)
}

/// Weighted Random selection: probabilistic according to weights.
fn select_weighted_random(pool: &ServicePool, count: usize) -> Option<u32> {
    // Sum of weights for live, eligible instances.
    let mut total_weight: u64 = 0;
    let mut weights = [0u64; MAX_INSTANCES];

    for idx in 0..count {
        let inst = &pool.instances[idx];
        if instance_selectable(inst) {
            weights[idx] = inst.weight as u64;
            total_weight += weights[idx];
        }
    }

    if total_weight == 0 {
        return None;
    }

    // Pseudo-random via TSC
    let seed = read_tsc();
    let mut rng = seed;
    rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
    let threshold = (rng >> 32) as u64 % total_weight;

    let mut cumulative: u64 = 0;
    for idx in 0..count {
        cumulative += weights[idx];
        if cumulative > threshold {
            return Some(pool.instances[idx].pid);
        }
    }

    for idx in (0..count).rev() {
        if instance_selectable(&pool.instances[idx]) {
            return Some(pool.instances[idx].pid);
        }
    }
    None
}

/// Priority-Based selection: instance with the highest priority.
fn select_priority_based(pool: &ServicePool, count: usize) -> Option<u32> {
    let mut best_idx: Option<usize> = None;
    let mut best_priority: u8 = 0;

    for idx in 0..count {
        let inst = &pool.instances[idx];
        if !instance_selectable(inst) {
            continue;
        }

        if inst.priority > best_priority {
            best_priority = inst.priority;
            best_idx = Some(idx);
        }
    }

    best_idx.map(|idx| pool.instances[idx].pid)
}

// ── Circuit Breaker ──────────────────────────────────────────────────────────

/// Checks the circuit breaker state for a PID.
pub fn check_circuit(pid: u32) -> CircuitState {
    let now = read_tsc();
    let circuits = CIRCUITS.lock();

    for circuit in circuits.iter() {
        if circuit.active.load(Ordering::Acquire) != 0 && circuit.pid == pid {
            let state = CircuitState::from_u8(circuit.state.load(Ordering::Acquire))
                .unwrap_or(CircuitState::Closed);

            match state {
                CircuitState::Open => {
                    let last = circuit.last_failure_tsc.load(Ordering::Acquire);
                    if now.wrapping_sub(last) > CIRCUIT_OPEN_DURATION_TSC {
                        drop(circuits);
                        set_circuit_state(pid, CircuitState::HalfOpen);
                        return CircuitState::HalfOpen;
                    }
                    return CircuitState::Open;
                }
                CircuitState::HalfOpen => {
                    let last = circuit.last_failure_tsc.load(Ordering::Acquire);
                    if now.wrapping_sub(last) > CIRCUIT_HALF_OPEN_DURATION_TSC {
                        // Expired without recovery → transition back to Open.
                        drop(circuits);
                        set_circuit_state(pid, CircuitState::Open);
                        return CircuitState::Open;
                    }
                    return CircuitState::HalfOpen;
                }
                CircuitState::Closed => {
                    return CircuitState::Closed;
                }
            }
        }
    }

    // No circuit = closed (all traffic passes)
    CircuitState::Closed
}

/// Updates the circuit breaker state.
fn set_circuit_state(pid: u32, new_state: CircuitState) {
    let mut circuits = CIRCUITS.lock();
    let now = read_tsc();

    for circuit in circuits.iter() {
        if circuit.active.load(Ordering::Acquire) != 0 && circuit.pid == pid {
            circuit.state.store(new_state as u8, Ordering::Release);
            if new_state == CircuitState::HalfOpen {
                circuit.half_open_successes.store(0, Ordering::Release);
                circuit.last_failure_tsc.store(now, Ordering::Release);
            } else if new_state == CircuitState::Open {
                circuit.last_failure_tsc.store(now, Ordering::Release);
            }
            return;
        }
    }

    // Create a new circuit if needed
    if new_state == CircuitState::Open {
        for circuit in circuits.iter_mut() {
            if circuit.active.load(Ordering::Acquire) == 0 {
                circuit.pid = pid;
                circuit.failure_count.store(CIRCUIT_FAILURE_THRESHOLD, Ordering::Release);
                circuit.last_failure_tsc.store(read_tsc(), Ordering::Release);
                circuit.state.store(CircuitState::Open as u8, Ordering::Release);
                circuit.half_open_successes.store(0, Ordering::Release);
                circuit.active.store(1, Ordering::Release);
                return;
            }
        }
    }
}

/// Records a failure for an instance (circuit breaker).
pub fn record_failure(pid: u32) {
    let mut circuits = CIRCUITS.lock();

    for circuit in circuits.iter() {
        if circuit.active.load(Ordering::Acquire) != 0 && circuit.pid == pid {
            let state = CircuitState::from_u8(circuit.state.load(Ordering::Acquire))
                .unwrap_or(CircuitState::Closed);

            match state {
                CircuitState::Closed => {
                    let failures = circuit.failure_count.fetch_add(1, Ordering::AcqRel) + 1;
                    if failures >= CIRCUIT_FAILURE_THRESHOLD {
                        circuit.state.store(CircuitState::Open as u8, Ordering::Release);
                        circuit.last_failure_tsc.store(read_tsc(), Ordering::Release);
                    }
                }
                CircuitState::HalfOpen => {
                    // Failure in half-open → transition back to open
                    circuit.state.store(CircuitState::Open as u8, Ordering::Release);
                    circuit.last_failure_tsc.store(read_tsc(), Ordering::Release);
                    circuit.half_open_successes.store(0, Ordering::Release);
                }
                CircuitState::Open => {
                    // Already open, just update the TSC
                    circuit.last_failure_tsc.store(read_tsc(), Ordering::Release);
                }
            }
            return;
        }
    }

    // Create a circuit for this PID
    for circuit in circuits.iter_mut() {
        if circuit.active.load(Ordering::Acquire) == 0 {
            circuit.pid = pid;
            circuit.failure_count.store(1, Ordering::Release);
            circuit.last_failure_tsc.store(read_tsc(), Ordering::Release);
            circuit.state.store(CircuitState::Closed as u8, Ordering::Release);
            circuit.active.store(1, Ordering::Release);
            return;
        }
    }
}

/// Records a success for an instance (circuit breaker).
pub fn record_success(pid: u32) {
    let circuits = CIRCUITS.lock();

    for circuit in circuits.iter() {
        if circuit.active.load(Ordering::Acquire) != 0 && circuit.pid == pid {
            let state = CircuitState::from_u8(circuit.state.load(Ordering::Acquire))
                .unwrap_or(CircuitState::Closed);

            match state {
                CircuitState::HalfOpen => {
                    let successes = circuit.half_open_successes.fetch_add(1, Ordering::AcqRel) + 1;
                    if successes >= 3 {
                        // Enough successes → close the circuit
                        circuit.state.store(CircuitState::Closed as u8, Ordering::Release);
                        circuit.failure_count.store(0, Ordering::Release);
                    }
                }
                CircuitState::Closed => {
                    // Decrement the failure counter
                    let current = circuit.failure_count.load(Ordering::Acquire);
                    if current > 0 {
                        circuit.failure_count.store(current - 1, Ordering::Release);
                    }
                }
                CircuitState::Open => {
                    // Ignore successes while the circuit is open
                }
            }
            return;
        }
    }
}

// ── Pool Management ──────────────────────────────────────────────────────────

/// Registers a new instance in a service pool.
pub fn register_instance(service_id: u32, pid: u32, weight: u32, priority: u8) -> bool {
    let mut pools = POOLS.lock();
    let pool_count = POOL_COUNT.load(Ordering::Acquire) as usize;

    // Find the existing pool or create a new one
    let pool_idx = {
        let mut found = None;
        for i in 0..pool_count.min(MAX_POOLS) {
            if pools[i].active.load(Ordering::Acquire) != 0 && pools[i].service_id == service_id {
                found = Some(i);
                break;
            }
        }
        found
    };

    let pool_idx = match pool_idx {
        Some(idx) => idx,
        None => {
            // Create a new pool
            let mut new_idx = None;
            for i in 0..MAX_POOLS {
                if pools[i].active.load(Ordering::Acquire) == 0 {
                    pools[i].service_id = service_id;
                    pools[i].active.store(1, Ordering::Release);
                    pools[i].instance_count.store(0, Ordering::Release);
                    pools[i].round_robin_index.store(0, Ordering::Release);
                    pools[i].strategy.store(LoadStrategy::RoundRobin as u8, Ordering::Release);
                    POOL_COUNT.fetch_add(1, Ordering::Release);
                    new_idx = Some(i);
                    break;
                }
            }
            match new_idx {
                Some(idx) => idx,
                None => return false,
            }
        }
    };

    let pool = &mut pools[pool_idx];
    let count = pool.instance_count.load(Ordering::Acquire) as usize;

    // Check if the instance already exists
    for i in 0..count.min(MAX_INSTANCES) {
        if pool.instances[i].active.load(Ordering::Acquire) != 0 && pool.instances[i].pid == pid {
            // Update weight and priority
            pool.instances[i].weight = weight;
            pool.instances[i].priority = priority;
            return true;
        }
    }

    // Add a new instance
    if count >= MAX_INSTANCES {
        return false;
    }

    pool.instances[count].pid = pid;
    pool.instances[count].weight = weight;
    pool.instances[count].priority = priority;
    pool.instances[count].load_score.store(0, Ordering::Release);
    pool.instances[count].is_alive.store(1, Ordering::Release);
    pool.instances[count].last_heartbeat_tsc.store(read_tsc(), Ordering::Release);
    pool.instances[count].pending_messages.store(0, Ordering::Release);
    pool.instances[count].avg_latency.store(0, Ordering::Release);
    pool.instances[count].error_rate.store(0, Ordering::Release);
    pool.instances[count].active.store(1, Ordering::Release);
    pool.instance_count.fetch_add(1, Ordering::Release);

    true
}

/// Removes an instance from a pool, compacting the array to preserve [0..count).
pub fn unregister_instance(service_id: u32, pid: u32) -> bool {
    let mut pools = POOLS.lock();

    for i in 0..MAX_POOLS {
        if pools[i].active.load(Ordering::Acquire) != 0 && pools[i].service_id == service_id {
            let count = (pools[i].instance_count.load(Ordering::Acquire) as usize).min(MAX_INSTANCES);
            for j in 0..count {
                if pools[i].instances[j].active.load(Ordering::Acquire) != 0 && pools[i].instances[j].pid == pid {
                    let last = count - 1;
                    if j != last {
                        pools[i].instances[j].pid = pools[i].instances[last].pid;
                        pools[i].instances[j].load_score.store(
                            pools[i].instances[last].load_score.load(Ordering::Acquire),
                            Ordering::Release,
                        );
                        pools[i].instances[j].weight = pools[i].instances[last].weight;
                        pools[i].instances[j].priority = pools[i].instances[last].priority;
                        pools[i].instances[j].is_alive.store(
                            pools[i].instances[last].is_alive.load(Ordering::Acquire),
                            Ordering::Release,
                        );
                        pools[i].instances[j].last_heartbeat_tsc.store(
                            pools[i].instances[last].last_heartbeat_tsc.load(Ordering::Acquire),
                            Ordering::Release,
                        );
                        pools[i].instances[j].pending_messages.store(
                            pools[i].instances[last].pending_messages.load(Ordering::Acquire),
                            Ordering::Release,
                        );
                        pools[i].instances[j].avg_latency.store(
                            pools[i].instances[last].avg_latency.load(Ordering::Acquire),
                            Ordering::Release,
                        );
                        pools[i].instances[j].error_rate.store(
                            pools[i].instances[last].error_rate.load(Ordering::Acquire),
                            Ordering::Release,
                        );
                        pools[i].instances[j].active.store(
                            pools[i].instances[last].active.load(Ordering::Acquire),
                            Ordering::Release,
                        );
                    }
                    pools[i].instances[last].pid = 0;
                    pools[i].instances[last].active.store(0, Ordering::Release);
                    pools[i].instances[last].is_alive.store(0, Ordering::Release);
                    pools[i].instance_count.fetch_sub(1, Ordering::Release);
                    return true;
                }
            }
        }
    }
    false
}

/// Updates an instance's load and refreshes its heartbeat timestamp.
pub fn update_load(pid: u32, pending: u32, latency_tsc: u64) {
    let now = read_tsc();
    let pools = POOLS.lock();

    for pool in pools.iter() {
        if pool.active.load(Ordering::Acquire) == 0 { continue; }
        let count = pool.instance_count.load(Ordering::Acquire) as usize;
        for j in 0..count.min(MAX_INSTANCES) {
            if pool.instances[j].active.load(Ordering::Acquire) != 0 && pool.instances[j].pid == pid {
                pool.instances[j].pending_messages.store(pending, Ordering::Release);
                pool.instances[j].avg_latency.store(latency_tsc, Ordering::Release);
                pool.instances[j].load_score.store(pending, Ordering::Release);
                pool.instances[j].last_heartbeat_tsc.store(now, Ordering::Release);
                pool.instances[j].is_alive.store(1, Ordering::Release);
                return;
            }
        }
    }
}

/// Checks an instance's health via its heartbeat.
pub fn check_health(pid: u32) -> bool {
    let now = read_tsc();
    let pools = POOLS.lock();

    for pool in pools.iter() {
        if pool.active.load(Ordering::Acquire) == 0 { continue; }
        let count = pool.instance_count.load(Ordering::Acquire) as usize;
        for j in 0..count.min(MAX_INSTANCES) {
            if pool.instances[j].active.load(Ordering::Acquire) != 0 && pool.instances[j].pid == pid {
                let last = pool.instances[j].last_heartbeat_tsc.load(Ordering::Acquire);
                return now.wrapping_sub(last) < HEARTBEAT_TIMEOUT_TSC;
            }
        }
    }
    false
}

/// Rebalances instances when an instance joins or leaves.
pub fn rebalance(service_id: u32) {
    // Reset round-robin for fair distribution
    let pools = POOLS.lock();

    for pool in pools.iter() {
        if pool.active.load(Ordering::Acquire) != 0 && pool.service_id == service_id {
            pool.round_robin_index.store(0, Ordering::Release);
            return;
        }
    }
}

/// Initializes the load balancer.
pub fn load_balancer_init() {
    // Pools are created dynamically as services register via IPC.
}
