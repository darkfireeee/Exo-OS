//! Instances of a service, and what is known of each.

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
pub(super) struct ServiceInstance {
    pub(super) pid: u32,
    pub(super) endpoint: u32,
    pub(super) load_score: AtomicU32,
    pub(super) weight: u32,
    pub(super) priority: u8,
    pub(super) is_alive: AtomicU8,
    pub(super) heartbeat_tracked: AtomicU8,
    pub(super) last_heartbeat_ns: AtomicU64,
    pub(super) pending_messages: AtomicU32,
    pub(super) avg_latency_ns: AtomicU64,
    pub(super) error_rate: AtomicU32,
    pub(super) active: AtomicU8,
}

impl ServiceInstance {
    pub(super) const fn new() -> Self {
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

    pub(super) fn reset(&mut self) {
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
pub(super) struct ServicePool {
    pub(super) service_id: u32,
    pub(super) instances: [ServiceInstance; MAX_INSTANCES],
    pub(super) instance_count: AtomicU32,
    pub(super) round_robin_index: AtomicU32,
    pub(super) strategy: AtomicU8,
    pub(super) active: AtomicU8,
}

impl ServicePool {
    pub(super) const fn new() -> Self {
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
pub(super) struct CircuitBreaker {
    pub(super) pid: u32,
    pub(super) failure_count: AtomicU32,
    pub(super) last_transition_ns: AtomicU64,
    pub(super) state: AtomicU8,
    pub(super) half_open_successes: AtomicU32,
    pub(super) active: AtomicU8,
}

impl CircuitBreaker {
    pub(super) const fn new() -> Self {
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
