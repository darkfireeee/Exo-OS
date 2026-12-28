//! The queues of all processors, one lock for each.

use super::super::preempt::{IrqGuard, MAX_CPUS};
use super::super::task::CpuId;
use crate::scheduler::sync::held;
use core::mem::MaybeUninit;
use core::ops::{Deref, DerefMut};
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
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
pub(super) struct RqSpinLock(pub(super) AtomicU64);

static RQ_LOCKS: [RqSpinLock; MAX_CPUS] =
    [const { RqSpinLock(AtomicU64::new(0)) }; MAX_CPUS];

static RUNQUEUE_INITIALIZED: AtomicBool = AtomicBool::new(false);
pub(super) static RUNQUEUE_NR_CPUS: AtomicU32 = AtomicU32::new(0);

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
    let entry = held::want(core::ptr::from_ref(&RQ_LOCKS[idx].0).cast(), held::give_back_word);
    while RQ_LOCKS[idx]
        .0
        .compare_exchange_weak(0, entry, Ordering::Acquire, Ordering::Relaxed)
        .is_err()
    {
        core::hint::spin_loop();
    }
}

#[inline(always)]
fn release_rq_spinlock(idx: usize) {
    RQ_LOCKS[idx].0.store(0, Ordering::Release);
    held::no_longer(core::ptr::from_ref(&RQ_LOCKS[idx].0).cast());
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
        self.publish();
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

/// How many threads wait in each queue, as its last user has left it: for those who only want to know whether it is worth
/// taking the kernel.
#[repr(align(64))]
struct Waiting(AtomicU32);

static WAITING: [Waiting; MAX_CPUS] = [const { Waiting(AtomicU32::new(0)) }; MAX_CPUS];

/// Threads that wait for the processor `cpu`. No lock is needed, and it may have changed already.
pub fn waiting(cpu: CpuId) -> u32 {
    WAITING[cpu.0 as usize % MAX_CPUS].0.load(Ordering::Acquire)
}

/// The same for the other processor that has the most.
pub fn most_waiting_elsewhere(here: CpuId) -> u32 {
    let count = RUNQUEUE_NR_CPUS.load(Ordering::Relaxed);
    (0..count).filter(|&cpu| cpu != here.0).map(|cpu| waiting(CpuId(cpu))).max().unwrap_or(0)
}

impl RunQueueGuard {
    /// Before the lock is given back: who is told that a thread waits (`notify_cpu_reschedule`) then sees it.
    #[inline(always)]
    fn publish(&self) {
        let (told, now) = (&WAITING[self.cpu_idx].0, self.nr_running_usize() as u32);
        if told.load(Ordering::Relaxed) != now {
            told.store(now, Ordering::Release);
        }
    }
}

impl Drop for RunQueueGuard {
    #[inline(always)]
    fn drop(&mut self) {
        self.publish();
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
            RQ_LOCKS[i].0.store(0, Ordering::Relaxed);
            PER_CPU_RQ[i].write(PerCpuRunQueue::new(CpuId(i as u32)));
        }
    }
    RUNQUEUE_NR_CPUS.store(configured_cpus as u32, Ordering::Release);
    RUNQUEUE_INITIALIZED.store(true, Ordering::Release);
}
