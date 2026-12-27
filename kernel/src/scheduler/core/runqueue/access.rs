//! The queues of all processors, one lock for each.

use super::super::preempt::{IrqGuard, MAX_CPUS};
use super::super::task::CpuId;
use core::mem::MaybeUninit;
use core::ops::{Deref, DerefMut};
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use super::queue::PerCpuRunQueue;

// ─────────────────────────────────────────────────────────────────────────────
// Constants
// ─────────────────────────────────────────────────────────────────────────────

/// Number of threads that the system may have, from the size of the memory: one for 128 KiB.
/// The creation of threads stops there, and each queue has that much room.
pub fn max_threads() -> usize {
    (crate::memory::physical::stats::total_pages() / 32).clamp(1024, 16384)
}

// ─────────────────────────────────────────────────────────────────────────────
// Global run queue array — 1 per CPU, protected by per-CPU IRQ-safe spinlocks
// ─────────────────────────────────────────────────────────────────────────────

static mut PER_CPU_RQ: [MaybeUninit<PerCpuRunQueue>; MAX_CPUS] = {
    // SAFETY: MaybeUninit::uninit() is valid for uninitialized storage.
    unsafe { MaybeUninit::uninit().assume_init() }
};
#[repr(C, align(64))]
pub(super) struct RqSpinLock(pub(super) AtomicBool, pub(super) [u8; 63]);

static RQ_LOCKS: [RqSpinLock; MAX_CPUS] =
    [const { RqSpinLock(AtomicBool::new(false), [0u8; 63]) }; MAX_CPUS];

static RUNQUEUE_INITIALIZED: AtomicBool = AtomicBool::new(false);
static RUNQUEUE_NR_CPUS: AtomicU32 = AtomicU32::new(0);

#[inline(always)]
fn validate_cpu_rq(cpu: CpuId) -> usize {
    assert!(
        (cpu.0 as usize) < MAX_CPUS,
        "run_queue: cpu {} hors limites (MAX_CPUS={})",
        cpu.0,
        MAX_CPUS,
    );
    assert!(
        RUNQUEUE_INITIALIZED.load(Ordering::Acquire),
        "run_queue: appele avant init_percpu()",
    );
    let configured_cpus = RUNQUEUE_NR_CPUS.load(Ordering::Acquire);
    assert!(
        cpu.0 < configured_cpus,
        "run_queue: cpu {} non initialise (nr_cpus={})",
        cpu.0,
        configured_cpus,
    );
    cpu.0 as usize
}

#[inline(always)]
fn acquire_rq_spinlock(idx: usize) {
    while RQ_LOCKS[idx]
        .0
        .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
        .is_err()
    {
        core::hint::spin_loop();
    }
}

#[inline(always)]
fn release_rq_spinlock(idx: usize) {
    RQ_LOCKS[idx].0.store(false, Ordering::Release);
}

/// RAII guard for exclusive IRQ-safe access to a CPU's `PerCpuRunQueue`.
pub struct RunQueueGuard {
    cpu_idx: usize,
    irq: IrqGuard,
}

impl RunQueueGuard {
    /// Releases the run-queue spinlock and preemption depth while keeping IRQs
    /// disabled, returning saved `RFLAGS` for restoration after `context_switch`.
    #[inline(always)]
    pub fn unlock_keep_irqs(self) -> u64 {
        let cpu_idx = self.cpu_idx;
        let irq = unsafe { core::ptr::read(&self.irq) };
        core::mem::forget(self);
        release_rq_spinlock(cpu_idx);
        irq.release_keep_irqs_disabled()
    }
}

impl Deref for RunQueueGuard {
    type Target = PerCpuRunQueue;

    #[inline(always)]
    fn deref(&self) -> &Self::Target {
        unsafe { PER_CPU_RQ[self.cpu_idx].assume_init_ref() }
    }
}

impl DerefMut for RunQueueGuard {
    #[inline(always)]
    fn deref_mut(&mut self) -> &mut Self::Target {
        unsafe { PER_CPU_RQ[self.cpu_idx].assume_init_mut() }
    }
}

impl Drop for RunQueueGuard {
    #[inline(always)]
    fn drop(&mut self) {
        release_rq_spinlock(self.cpu_idx);
    }
}

/// Acquires the IRQ-safe per-CPU spinlock and returns an exclusive guard for `cpu`'s run queue.
///
/// # Safety
/// The run queue MUST have been initialized by `init_percpu` prior to any call.
/// Callers must never hold a `RunQueueGuard` across `context_switch()` (`unlock_keep_irqs` first).
#[inline(always)]
pub unsafe fn run_queue(cpu: CpuId) -> RunQueueGuard {
    let idx = validate_cpu_rq(cpu);
    let irq = IrqGuard::new();
    acquire_rq_spinlock(idx);
    RunQueueGuard { cpu_idx: idx, irq }
}

/// Initializes run queues for all CPUs.
/// Called from `scheduler::init()` — step 2 of sequence.
pub fn init_percpu(nr_cpus: usize) {
    RUNQUEUE_INITIALIZED.store(false, Ordering::Release);
    let configured_cpus = nr_cpus.min(MAX_CPUS);
    // SAFETY: init called once, prior to any user thread.
    unsafe {
        for i in 0..configured_cpus {
            RQ_LOCKS[i].0.store(false, Ordering::Relaxed);
            PER_CPU_RQ[i].write(PerCpuRunQueue::new(CpuId(i as u32)));
        }
    }
    RUNQUEUE_NR_CPUS.store(configured_cpus as u32, Ordering::Release);
    RUNQUEUE_INITIALIZED.store(true, Ordering::Release);
}
