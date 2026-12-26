// kernel/src/scheduler/stats/per_cpu.rs
//
// ═══════════════════════════════════════════════════════════════════════════════
// Per-CPU statistics — high-performance atomic counters
// ═══════════════════════════════════════════════════════════════════════════════

use crate::scheduler::smp::topology::MAX_CPUS;
use core::sync::atomic::{AtomicU64, Ordering};

// ─────────────────────────────────────────────────────────────────────────────
// Per-CPU statistics block (cache-aligned to 64 bytes)
// ─────────────────────────────────────────────────────────────────────────────

#[repr(C, align(64))]
pub struct CpuStats {
    pub context_switches: AtomicU64,
    pub involuntary_sw: AtomicU64,
    pub voluntary_sw: AtomicU64,
    pub migrations_sent: AtomicU64,
    pub migrations_rcvd: AtomicU64,
    pub idle_time_ns: AtomicU64,
    pub run_time_ns: AtomicU64,
    pub ticks: AtomicU64,
}

impl Default for CpuStats {
    fn default() -> Self {
        Self::new()
    }
}

impl CpuStats {
    const fn new() -> Self {
        Self {
            context_switches: AtomicU64::new(0),
            involuntary_sw: AtomicU64::new(0),
            voluntary_sw: AtomicU64::new(0),
            migrations_sent: AtomicU64::new(0),
            migrations_rcvd: AtomicU64::new(0),
            idle_time_ns: AtomicU64::new(0),
            run_time_ns: AtomicU64::new(0),
            ticks: AtomicU64::new(0),
        }
    }
}

static CPU_STATS: [CpuStats; MAX_CPUS] = [const { CpuStats::new() }; MAX_CPUS];

// ─────────────────────────────────────────────────────────────────────────────
// Accessors
// ─────────────────────────────────────────────────────────────────────────────

pub fn inc_ticks(cpu: usize) {
    if let Some(s) = CPU_STATS.get(cpu) {
        s.ticks.fetch_add(1, Ordering::Relaxed);
    }
}

/// How many times the clock of this processor has ticked.
pub fn ticks(cpu: usize) -> u64 {
    CPU_STATS.get(cpu).map_or(0, |s| s.ticks.load(Ordering::Relaxed))
}
