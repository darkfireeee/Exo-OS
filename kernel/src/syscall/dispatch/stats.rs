//! # syscall/dispatch/stats.rs — How many calls, as `exo_perf_read` shows them

use crate::arch::x86_64::smp::percpu::MAX_CPUS;
use crate::arch::x86_64::smp::percpu::current_cpu_id;
use core::sync::atomic::{AtomicU64, Ordering};

/// The calls of one processor. It is alone on its line of the cache: no call waits for another processor to be counted.
#[repr(align(64))]
struct Counts {
    total: AtomicU64,
    fast: AtomicU64,
    slow: AtomicU64,
    enosys: AtomicU64,
}

static COUNTS: [Counts; MAX_CPUS] =
    [const { Counts { total: AtomicU64::new(0), fast: AtomicU64::new(0), slow: AtomicU64::new(0), enosys: AtomicU64::new(0) } }; MAX_CPUS];

#[inline]
fn mine() -> &'static Counts {
    &COUNTS[current_cpu_id() as usize % MAX_CPUS]
}

#[inline]
pub fn inc_total() {
    mine().total.fetch_add(1, Ordering::Relaxed);
}

#[inline]
pub fn inc_fast_path() {
    mine().fast.fetch_add(1, Ordering::Relaxed);
}

#[inline]
pub fn inc_slow_path() {
    mine().slow.fetch_add(1, Ordering::Relaxed);
}

#[inline]
pub fn inc_enosys() {
    mine().enosys.fetch_add(1, Ordering::Relaxed);
}

#[cfg(all(target_arch = "x86_64", debug_assertions))]
#[inline]
pub fn syscall_trace(_message: &[u8]) {}

#[cfg(not(all(target_arch = "x86_64", debug_assertions)))]
#[inline]
pub fn syscall_trace(_message: &[u8]) {}

#[cfg(all(target_arch = "x86_64", debug_assertions, exo_kernel_trace))]
#[inline]
pub fn exec_trace(message: &[u8]) {
    crate::arch::x86_64::terminal::debug_write(message);
}

#[cfg(not(all(target_arch = "x86_64", debug_assertions, exo_kernel_trace)))]
#[inline]
pub fn exec_trace(_message: &[u8]) {}

/// The calls that this processor has begun.
#[inline]
pub fn calls_here() -> u64 {
    mine().total.load(Ordering::Relaxed)
}

/// The calls of all the processors.
#[derive(Copy, Clone, Debug, Default)]
pub struct DispatchStats {
    pub total: u64,
    pub fast_path: u64,
    pub slow_path: u64,
    pub enosys: u64,
}

pub fn dispatch_stats() -> DispatchStats {
    let sum = |of: fn(&Counts) -> &AtomicU64| COUNTS.iter().map(|counts| of(counts).load(Ordering::Relaxed)).sum();
    DispatchStats { total: sum(|c| &c.total), fast_path: sum(|c| &c.fast), slow_path: sum(|c| &c.slow), enosys: sum(|c| &c.enosys) }
}
