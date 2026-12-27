//! Ordinary threads: the one that has run least goes first.

use crate::scheduler::policies::cfs::CFS_WAKEUP_PREEMPT_NS;
use super::super::task::ThreadControlBlock;
use alloc::vec::Vec;
use core::ptr::NonNull;
use core::sync::atomic::{AtomicU64, Ordering};

/// Minimal CFS granularity (µs).
pub const CFS_MIN_GRANULARITY_US: u64 = 750;
/// Target CFS latency (ms).
pub const CFS_TARGET_LATENCY_MS: u64 = 6;
/// Time that a new thread is supposed to have run already.
pub(super) const NEW_THREAD_DEBIT_NS: u64 = CFS_TARGET_LATENCY_MS * 1_000_000;

// ─────────────────────────────────────────────────────────────────────────────
// CFS Run Queue — array sorted by vruntime (O(n) insertion, O(1) pick)
//
// An array of TCB pointers sorted by ascending vruntime (index 0 = smallest).
// O(n) insertion is acceptable because pick_next_task is O(1) (priority).
// ─────────────────────────────────────────────────────────────────────────────

pub(super) struct CfsRunQueue {
    /// Array of TCB pointers sorted by ascending vruntime.
    /// Never grows past the capacity it got at boot.
    pub(super) tasks: Vec<NonNull<ThreadControlBlock>>,
    /// Weight sum for timeslice calculation.
    pub(super) weight_sum: u64,
    /// Current minimum vruntime (CFS base value).
    pub(super) min_vruntime: AtomicU64,
    /// Of those that have woken since the last choice, the one that has had the least. It may have left the queue
    /// since: to be looked for there before anything else.
    pub(super) woken: Option<NonNull<ThreadControlBlock>>,
}

impl CfsRunQueue {
    pub(super) fn new(capacity: usize) -> Self {
        Self {
            tasks: Vec::with_capacity(capacity),
            weight_sum: 0,
            min_vruntime: AtomicU64::new(0),
            woken: None,
        }
    }

    /// Enqueues a CFS thread maintaining vruntime sorting.
    /// O(log n) bisection insertion + O(n) shift in worst case.
    pub(super) fn enqueue(&mut self, tcb: NonNull<ThreadControlBlock>) -> bool {
        if self.tasks.len() == self.tasks.capacity() {
            return false;
        }

        // SAFETY: tcb is a valid NonNull — same invariant as enqueue().
        let tcb_ref = unsafe { tcb.as_ref() };
        let weight = tcb_ref.priority.cfs_weight();
        crate::scheduler::policies::cfs::normalize_vruntime_on_enqueue(tcb_ref, self.min_vruntime.load(Ordering::Relaxed));
        let vr = tcb_ref.vruntime.load(Ordering::Acquire);

        let pos = self.tasks.partition_point(|task| {
            // SAFETY: a queued thread is alive.
            unsafe { task.as_ref() }.vruntime.load(Ordering::Acquire) <= vr
        });
        self.tasks.insert(pos, tcb);
        self.weight_sum = self.weight_sum.saturating_add(weight as u64);
        true
    }

    /// Dequeues the thread that has had the least, or one that has just woken if it is close to it.
    pub(super) fn dequeue_min(&mut self) -> Option<NonNull<ThreadControlBlock>> {
        // SAFETY: a queued thread is alive.
        let time_of = |task: &NonNull<ThreadControlBlock>| unsafe { task.as_ref() }.vruntime.load(Ordering::Relaxed);
        let clock = time_of(self.tasks.first()?);
        let woken = self.woken.take().and_then(|woken| self.tasks.iter().position(|&task| task == woken));
        let at = woken.filter(|&at| time_of(&self.tasks[at]) <= clock.saturating_add(CFS_WAKEUP_PREEMPT_NS)).unwrap_or(0);
        let tcb = self.tasks.remove(at);

        // SAFETY: tcb is a valid NonNull — same invariant as enqueue().
        let weight = unsafe { tcb.as_ref() }.priority.cfs_weight() as u64;
        self.weight_sum = self.weight_sum.saturating_sub(weight);
        // SAFETY: as above.
        unsafe { tcb.as_ref() }.clear_queued();

        // The clock of this processor is that of the thread that has run the least. Also when nobody else
        // waits, otherwise the next one to come would have hours to catch up.
        self.min_vruntime.fetch_max(clock, Ordering::Release);

        Some(tcb)
    }

    /// Removes a specific thread (wakeup / migration).
    pub(super) fn remove(&mut self, target: NonNull<ThreadControlBlock>) -> bool {
        let Some(i) = self.tasks.iter().position(|&task| task == target) else {
            return false;
        };
        self.tasks.remove(i);
        self.woken = self.woken.filter(|&woken| woken != target);
        // SAFETY: target is a valid NonNull — same invariant as enqueue().
        let weight = unsafe { target.as_ref() }.priority.cfs_weight() as u64;
        self.weight_sum = self.weight_sum.saturating_sub(weight);
        true
    }
}
