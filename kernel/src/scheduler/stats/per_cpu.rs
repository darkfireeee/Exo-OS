//! How many times the clock of each processor has ticked, and a long system call has made room there.

use crate::scheduler::smp::topology::MAX_CPUS;
use core::sync::atomic::{AtomicU64, Ordering};

/// One line of cache for each processor.
#[repr(align(64))]
struct Count(AtomicU64);

static TICKS: [Count; MAX_CPUS] = [const { Count(AtomicU64::new(0)) }; MAX_CPUS];
static ROOMS: [Count; MAX_CPUS] = [const { Count(AtomicU64::new(0)) }; MAX_CPUS];

pub fn inc_ticks(cpu: usize) {
    if let Some(ticks) = TICKS.get(cpu) {
        ticks.0.fetch_add(1, Ordering::Relaxed);
    }
}

pub fn ticks(cpu: usize) -> u64 {
    TICKS.get(cpu).map_or(0, |ticks| ticks.0.load(Ordering::Relaxed))
}

pub fn inc_rooms(cpu: usize) {
    if let Some(rooms) = ROOMS.get(cpu) {
        rooms.0.fetch_add(1, Ordering::Relaxed);
    }
}

pub fn rooms(cpu: usize) -> u64 {
    ROOMS.get(cpu).map_or(0, |rooms| rooms.0.load(Ordering::Relaxed))
}
