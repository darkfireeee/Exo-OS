//! exo-observability — Exo-OS observability, tracing, and telemetry primitives
//!
//! Specification: docs/Vision v0.2.0/SPEC-EXO-OBSERVABILITY.md
//! Provides lock-free tracing, latency histograms (log2), and
//! immediate diagnostic output on QEMU port 0xE9.

#![no_std]

pub mod e9_log;

use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
pub use e9_log::{write_byte_e9, write_bytes_e9, write_str_e9};
use log::Level;

/// Lightweight trace event record (24 bytes)
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct TraceEvent {
    pub timestamp_ns: u64,
    pub event_id: u32,
    pub thread_id: u32,
    pub payload: u64,
}

/// Lock-free trace ring buffer with fixed capacity N (power of 2)
pub struct TraceRingBuffer<const N: usize> {
    head: AtomicUsize,
    buffer: [TraceEvent; N],
}

impl<const N: usize> TraceRingBuffer<N> {
    pub const fn new() -> Self {
        assert!(N > 0 && (N & (N - 1)) == 0, "N doit être une puissance de deux");
        Self {
            head: AtomicUsize::new(0),
            buffer: [TraceEvent {
                timestamp_ns: 0,
                event_id: 0,
                thread_id: 0,
                payload: 0,
            }; N],
        }
    }

    /// Records an event concurrently without blocking
    #[inline]
    pub fn record(&mut self, event: TraceEvent) {
        let idx = self.head.fetch_add(1, Ordering::Relaxed) & (N - 1);
        self.buffer[idx] = event;
    }

    /// Retrieves the last recorded event
    #[inline]
    pub fn last_event(&self) -> Option<TraceEvent> {
        let cur = self.head.load(Ordering::Relaxed);
        if cur == 0 {
            None
        } else {
            let idx = (cur - 1) & (N - 1);
            Some(self.buffer[idx])
        }
    }

    /// Total number of events recorded since startup
    #[inline(always)]
    pub fn total_recorded(&self) -> usize {
        self.head.load(Ordering::Relaxed)
    }
}

/// Allocation-free latency histogram with logarithmic granularity (log2)
pub struct LatencyHistogram {
    /// 64 buckets corresponding to log2(nanoseconds)
    buckets: [AtomicU64; 64],
}

impl LatencyHistogram {
    pub const fn new() -> Self {
        // Static initialization without incompatible const macro
        const ZERO: AtomicU64 = AtomicU64::new(0);
        Self {
            buckets: [ZERO; 64],
        }
    }

    /// Records a latency measurement in nanoseconds
    #[inline]
    pub fn observe_ns(&self, duration_ns: u64) {
        let bucket = if duration_ns == 0 {
            0
        } else {
            (64 - duration_ns.leading_zeros() as usize).min(63)
        };
        self.buckets[bucket].fetch_add(1, Ordering::Relaxed);
    }

    /// Occurrence count for a specific log2 bucket
    #[inline]
    pub fn count_at_bucket(&self, bucket: usize) -> u64 {
        if bucket < 64 {
            self.buckets[bucket].load(Ordering::Relaxed)
        } else {
            0
        }
    }
}

impl Default for LatencyHistogram {
    fn default() -> Self {
        Self::new()
    }
}

/// Core atomic performance counters
#[derive(Default)]
pub struct PerfCounters {
    pub syscalls: AtomicU64,
    pub page_faults: AtomicU64,
    pub context_switches: AtomicU64,
    pub irq_count: AtomicU64,
    pub net_packets_rx: AtomicU64,
    pub net_packets_tx: AtomicU64,
}

impl PerfCounters {
    pub const fn new() -> Self {
        Self {
            syscalls: AtomicU64::new(0),
            page_faults: AtomicU64::new(0),
            context_switches: AtomicU64::new(0),
            irq_count: AtomicU64::new(0),
            net_packets_rx: AtomicU64::new(0),
            net_packets_tx: AtomicU64::new(0),
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Existing API compatibility
// ─────────────────────────────────────────────────────────────────────────────

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ExoLogRecord {
    pub level: Level,
    pub target: &'static str,
    pub code: u32,
}

pub const OBSERVABILITY_PORTS: &[(&str, &str, &str)] = &[
    ("log", "log-upstream", "kernel/Ring services facade"),
    ("tracing", "tracing-upstream", "Ring3 structured telemetry"),
];

pub const fn severity_score(level: Level) -> u8 {
    match level {
        Level::Error => 5,
        Level::Warn => 4,
        Level::Info => 3,
        Level::Debug => 2,
        Level::Trace => 1,
    }
}

pub fn observability_stress_signature(iterations: u32) -> u64 {
    let levels = [
        Level::Error,
        Level::Warn,
        Level::Info,
        Level::Debug,
        Level::Trace,
    ];
    let mut acc = 0x4558_4f4c_4f47_u64;
    for i in 0..iterations.max(1) {
        let level = levels[i as usize % levels.len()];
        let rec = ExoLogRecord {
            level,
            target: "exo",
            code: i,
        };
        acc = acc.rotate_left(7) ^ rec.code as u64 ^ severity_score(rec.level) as u64;
    }
    acc
}

