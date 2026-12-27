//! The pools and the circuits.

use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use super::kinds::{
    CircuitBreaker, CircuitState, LoadStrategy, MAX_CIRCUITS, MAX_POOLS, ServicePool,
};

// ── Static Storage ───────────────────────────────────────────────────────────

pub(super) static POOLS: spin::Mutex<[ServicePool; MAX_POOLS]> = spin::Mutex::new({
    const P: ServicePool = ServicePool::new();
    [P; MAX_POOLS]
});

pub(super) static POOL_COUNT: AtomicU32 = AtomicU32::new(0);

pub(super) static CIRCUITS: spin::Mutex<[CircuitBreaker; MAX_CIRCUITS]> = spin::Mutex::new({
    const C: CircuitBreaker = CircuitBreaker::new();
    [C; MAX_CIRCUITS]
});

static RNG_STATE: AtomicU64 = AtomicU64::new(0x9E37_79B9_7F4A_7C15);

#[inline]
pub(super) fn next_prng(entropy_ns: u64) -> u64 {
    let prev = RNG_STATE.fetch_add(0x9E37_79B9_7F4A_7C15, Ordering::Relaxed);
    // SplitMix64 mixing step (full 64-bit output).
    let mut z = prev ^ entropy_ns;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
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
