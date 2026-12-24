// kernel/src/scheduler/timer/deadline_timer.rs
//
// ═══════════════════════════════════════════════════════════════════════════════
// Deadline Timer — EDF scheduling based on absolute deadlines
// ═══════════════════════════════════════════════════════════════════════════════
//
// Manages SCHED_DEADLINE thread queue sorted by increasing absolute deadline.
// Integrates deadline miss detection and reprogramming of the next period.
// ═══════════════════════════════════════════════════════════════════════════════

use crate::scheduler::core::runqueue::max_threads;
use crate::scheduler::core::task::ThreadControlBlock;
use crate::scheduler::policies::deadline::{check_deadline_miss, refresh_deadline};
use crate::scheduler::smp::topology::MAX_CPUS;
use alloc::vec::Vec;
use core::ptr::NonNull;
use core::sync::atomic::{AtomicU64, Ordering};

// ─────────────────────────────────────────────────────────────────────────────
// Per-CPU EDF queue — sorted by increasing deadline_abs_ns
// ─────────────────────────────────────────────────────────────────────────────

struct DeadlineQueue {
    /// Sorted by increasing deadline. Never grows past the capacity it got at boot.
    tasks: Vec<NonNull<ThreadControlBlock>>,
}

// SAFETY: a queue is only used under the run queue lock of its CPU.
unsafe impl Send for DeadlineQueue {}
unsafe impl Sync for DeadlineQueue {}

impl DeadlineQueue {
    fn new() -> Self {
        Self { tasks: Vec::with_capacity(max_threads()) }
    }

    fn insert(&mut self, tcb: NonNull<ThreadControlBlock>) -> bool {
        if self.tasks.len() == self.tasks.capacity() {
            return false;
        }
        // SAFETY: a queued thread is alive.
        let deadline = |t: &NonNull<ThreadControlBlock>| unsafe { t.as_ref() }.deadline_abs.load(Ordering::Relaxed);
        let mine = deadline(&tcb);
        let pos = self.tasks.partition_point(|task| deadline(task) <= mine);
        self.tasks.insert(pos, tcb);
        true
    }

    /// Extracts thread with earliest deadline.
    fn pop_earliest(&mut self) -> Option<NonNull<ThreadControlBlock>> {
        (!self.tasks.is_empty()).then(|| self.tasks.remove(0))
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Global instances
// ─────────────────────────────────────────────────────────────────────────────

use core::mem::MaybeUninit;

static mut DL_QUEUES: [MaybeUninit<DeadlineQueue>; MAX_CPUS] =
    [const { MaybeUninit::uninit() }; MAX_CPUS];

pub static DL_ENQUEUES: AtomicU64 = AtomicU64::new(0);
pub static DL_DEQUEUES: AtomicU64 = AtomicU64::new(0);
pub static DL_MISS_EVENTS: AtomicU64 = AtomicU64::new(0);

// ─────────────────────────────────────────────────────────────────────────────
// Public API
// ─────────────────────────────────────────────────────────────────────────────

/// Initializes deadline queues.
///
/// # Safety
/// Called once from scheduler::init().
pub unsafe fn init(nr_cpus: usize) {
    for cpu in 0..nr_cpus.min(MAX_CPUS) {
        DL_QUEUES[cpu].write(DeadlineQueue::new());
    }
}

/// Enqueues a SCHED_DEADLINE thread into EDF queue of CPU `cpu`.
///
/// Refreshes absolute deadline via `refresh_deadline()` prior to insertion.
///
/// # Safety
/// Requires preemption disabled.
pub unsafe fn dl_enqueue(cpu: usize, tcb_ptr: NonNull<ThreadControlBlock>) -> bool {
    let tcb = &mut *tcb_ptr.as_ptr();
    refresh_deadline(tcb);
    let q = DL_QUEUES[cpu].assume_init_mut();
    if q.insert(tcb_ptr) {
        DL_ENQUEUES.fetch_add(1, Ordering::Relaxed);
        true
    } else {
        false
    }
}

/// Extracts highest priority EDF thread (earliest deadline).
///
/// # Safety
/// Requires preemption disabled.
pub unsafe fn dl_pick_next(cpu: usize) -> Option<NonNull<ThreadControlBlock>> {
    let q = DL_QUEUES[cpu].assume_init_mut();
    let tcb_opt = q.pop_earliest();
    if let Some(tcb) = tcb_opt {
        tcb.as_ref().clear_queued();
        DL_DEQUEUES.fetch_add(1, Ordering::Relaxed);
    }
    tcb_opt
}

/// Removes a specific SCHED_DEADLINE thread from EDF queue of CPU `cpu`.
/// Used during thread migration or termination.
///
/// # Safety
/// Requires preemption disabled.
pub unsafe fn dl_remove(cpu: usize, target: NonNull<ThreadControlBlock>) -> bool {
    let q = DL_QUEUES[cpu].assume_init_mut();
    let Some(i) = q.tasks.iter().position(|&task| task == target) else {
        return false;
    };
    q.tasks.remove(i);
    target.as_ref().clear_queued();
    true
}

/// Checks for deadline misses on CPU `cpu` on every tick.
///
/// # Safety
/// Requires preemption disabled.
pub unsafe fn dl_tick(cpu: usize) {
    let q = DL_QUEUES[cpu].assume_init_mut();
    for task in &q.tasks {
        if check_deadline_miss(task.as_ref()) {
            DL_MISS_EVENTS.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// Returns `true` if a runnable `SCHED_DEADLINE` thread is queued on CPU `cpu`.
///
/// # Safety
/// Caller holds the CPU's run queue lock (or preemption disabled on local CPU).
#[inline(always)]
pub unsafe fn dl_has_runnable(cpu: usize) -> bool {
    if cpu >= MAX_CPUS {
        return false;
    }
    !DL_QUEUES[cpu].assume_init_ref().tasks.is_empty()
}
