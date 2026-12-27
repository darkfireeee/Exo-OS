//! The queue of one processor: both kinds, and the idle thread.

use super::super::task::{CpuId, SchedPolicy, TaskState, ThreadControlBlock};
use core::ptr::NonNull;
use core::sync::atomic::Ordering;
use super::access::max_threads;
use super::fair::{CfsRunQueue, NEW_THREAD_DEBIT_NS};
use super::real_time::{RT_LEVELS, RT_QUEUE_NONE, RtRunQueue};
use super::stats::RunQueueStats;

/// Complete run queue for one logical CPU.
///
/// FIX-RQ-ALIGN-01: #[repr(C, align(64))] guarantees that two adjacent
/// PerCpuRunQueue entries in PER_CPU_RQ[MAX_CPUS] do not share cache lines on
/// their hot fields (stats, cpu, current) -> no SMP false sharing.
/// `stats` MUST stay at offset 0 so `yield_fast_path` in `fast_path.s` reads `stats.nr_running`.
#[repr(C, align(64))]
pub struct PerCpuRunQueue {
    /// Statistics (offset 0 — hardcoded in `fast_path.s`).
    pub stats: RunQueueStats,
    /// Owning CPU ID.
    pub cpu: CpuId,
    /// Real-time queue.
    pub(super) rt: RtRunQueue,
    /// CFS queue (fair scheduling).
    pub(super) cfs: CfsRunQueue,
    /// Idle thread for this CPU (always present, not counted in nr_running).
    pub idle_thread: Option<NonNull<ThreadControlBlock>>,
    /// Current thread (currently running).
    pub current: Option<NonNull<ThreadControlBlock>>,
    /// Clock vruntime — monotonic time used for CFS lag.
    pub clock_task_ns: u64,
}

// FIX-RQ-ALIGN-01 + fast_path.s yield_fast_path offset assertions.
const _: () = assert!(
    core::mem::align_of::<PerCpuRunQueue>() >= 64,
    "FIX-RQ-ALIGN-01: PerCpuRunQueue doit être aligné sur 64 octets minimum"
);
const _: () = assert!(
    core::mem::offset_of!(PerCpuRunQueue, stats)
        + core::mem::offset_of!(RunQueueStats, nr_running)
        == 40,
    "yield_fast_path (fast_path.s) expects stats.nr_running at offset 40"
);

impl PerCpuRunQueue {
    /// Creates a run queue for CPU `cpu`.
    pub fn new(cpu: CpuId) -> Self {
        Self {
            stats: RunQueueStats::new(),
            cpu,
            rt: RtRunQueue::new(max_threads()),
            cfs: CfsRunQueue::new(max_threads()),
            idle_thread: None,
            current: None,
            clock_task_ns: 0,
        }
    }

    #[inline(always)]
    fn dec_nr_running(&self) {
        let prev = self.stats.nr_running.fetch_sub(1, Ordering::Relaxed);
        self.update_load_avg(prev.saturating_sub(1) as u64);
    }

    /// Registers this CPU's idle thread (called once at boot).
    pub fn set_idle_thread(&mut self, idle: NonNull<ThreadControlBlock>) {
        // SAFETY: idle is valid, run queue owns it.
        unsafe { idle.as_ref() }
            .sched_state
            .fetch_or(super::super::task::SCHED_IDLE_BIT, Ordering::Relaxed);
        self.idle_thread = Some(idle);
    }

    /// Adds a thread to run queue according to its policy.
    ///
    /// INVARIANT: called with preemption disabled.
    /// Enqueues a thread that has never run. Each processor counts the time from its own start: what
    /// the parent has used counts only if it runs here (`parent`). The new one comes after those who
    /// wait, or a program that never stops making others would leave nothing to them.
    pub fn enqueue_new(&mut self, tcb: NonNull<ThreadControlBlock>, parent: Option<&ThreadControlBlock>) -> bool {
        let clock = self.cfs.min_vruntime.load(Ordering::Acquire);
        let start = parent.map_or(0, |parent| parent.vruntime.load(Ordering::Acquire)).max(clock);
        // SAFETY: tcb is a valid NonNull, not queued yet.
        unsafe { tcb.as_ref() }.vruntime.store(start.saturating_add(NEW_THREAD_DEBIT_NS), Ordering::Release);
        self.enqueue(tcb)
    }

    /// Follows the thread that runs: it is not in the queue. The clock never goes back, and never
    /// passes the first of those who wait.
    pub fn follow_running(&self, running: &ThreadControlBlock) {
        if !matches!(running.policy, SchedPolicy::Normal | SchedPolicy::Batch) || running.is_idle() {
            return;
        }
        // SAFETY: a queued thread is alive.
        let first = self.cfs.tasks.first().map_or(u64::MAX, |first| unsafe { first.as_ref() }.vruntime.load(Ordering::Relaxed));
        self.cfs.min_vruntime.fetch_max(running.vruntime.load(Ordering::Relaxed).min(first), Ordering::Release);
    }

    /// For a thread that has slept. It runs next if it is not more than [`CFS_WAKEUP_PREEMPT_NS`] ahead of the others:
    /// somebody has just answered it, or asks it something. Otherwise a few microseconds would send it behind a
    /// program that never stops. If several wake at once, the one that has had the least comes first.
    pub fn enqueue_woken(&mut self, tcb: NonNull<ThreadControlBlock>) -> bool {
        let is_queued = self.enqueue(tcb);
        // SAFETY: tcb is a valid NonNull, preemption disabled (invariant).
        if is_queued && matches!(unsafe { tcb.as_ref() }.policy, SchedPolicy::Normal | SchedPolicy::Batch) {
            // SAFETY: a queued thread is alive, and the former one is looked for first.
            let time_of = |task: NonNull<ThreadControlBlock>| unsafe { task.as_ref() }.vruntime.load(Ordering::Relaxed);
            let former = self.cfs.woken.filter(|woken| self.cfs.tasks.contains(woken));
            self.cfs.woken = Some(former.filter(|&former| time_of(former) <= time_of(tcb)).unwrap_or(tcb));
        }
        is_queued
    }

    pub fn enqueue(&mut self, tcb: NonNull<ThreadControlBlock>) -> bool {
        // SAFETY: tcb is a valid NonNull, preemption disabled (invariant).
        let tcb_ref = unsafe { tcb.as_ref() };
        if tcb_ref.state() != TaskState::Runnable {
            return false;
        }
        if !tcb_ref.try_mark_queued() {
            return false;
        }

        let policy = tcb_ref.policy;
        let enqueued = match policy {
            SchedPolicy::Fifo | SchedPolicy::RoundRobin => self.rt.enqueue(tcb),
            SchedPolicy::Normal | SchedPolicy::Batch => self.cfs.enqueue(tcb),
            SchedPolicy::Deadline => {
                // SCHED_DEADLINE -> dedicated EDF queue (earliest deadline first).
                // SAFETY: preemption disabled (INVARIANT), cpu.0 < MAX_CPUS guaranteed.
                unsafe {
                    crate::scheduler::timer::deadline_timer::dl_enqueue(self.cpu.0 as usize, tcb)
                }
            }
            SchedPolicy::Idle => false, /* handled by idle_thread */
        };
        if !enqueued {
            tcb_ref.clear_queued();
            debug_assert!(
                policy == SchedPolicy::Idle,
                "RunQueue::enqueue: file pleine ou échec d'enfilage pour {:?}",
                policy
            );
            return false;
        }
        let prev = self.stats.nr_running.fetch_add(1, Ordering::Relaxed);
        self.update_load_avg(prev as u64 + 1);
        true
    }

    /// Removes a specific thread from queue (migration, death signal).
    pub fn remove(&mut self, tcb: NonNull<ThreadControlBlock>) -> bool {
        // SAFETY: tcb is a valid NonNull, preemption disabled (invariant).
        let policy = unsafe { tcb.as_ref() }.policy;
        let removed = match policy {
            SchedPolicy::Fifo | SchedPolicy::RoundRobin => {
                // Search in the list of its level.
                // SAFETY: same invariant as for policy.
                let prio = (unsafe { tcb.as_ref() }.priority.0 as usize).min(RT_LEVELS - 1);
                let head = self.rt.heads[prio];
                if head == RT_QUEUE_NONE {
                    return false;
                }
                let mut cur = head;
                loop {
                    let entry_tcb = self.rt.entries[cur as usize].tcb;
                    if entry_tcb == Some(tcb) {
                        let prev_entry = self.rt.entries[cur as usize].prev;
                        let next_entry = self.rt.entries[cur as usize].next;
                        if prev_entry == RT_QUEUE_NONE {
                            self.rt.heads[prio] = next_entry;
                        } else {
                            self.rt.entries[prev_entry as usize].next = next_entry;
                        }
                        if next_entry != RT_QUEUE_NONE {
                            self.rt.entries[next_entry as usize].prev = prev_entry;
                        }
                        if self.rt.heads[prio] == RT_QUEUE_NONE {
                            self.rt.bitmap.clear(prio as u8);
                        }
                        self.rt.free_slot(cur as usize);
                        self.rt.count -= 1;
                        break true;
                    }
                    cur = self.rt.entries[cur as usize].next;
                    if cur == RT_QUEUE_NONE {
                        break false;
                    }
                }
            }
            SchedPolicy::Deadline => {
                // SCHED_DEADLINE -> remove from dedicated EDF queue.
                // SAFETY: DL_QUEUES initialized, preemption disabled.
                unsafe {
                    crate::scheduler::timer::deadline_timer::dl_remove(self.cpu.0 as usize, tcb)
                }
            }
            _ => self.cfs.remove(tcb),
        };
        if removed {
            unsafe { tcb.as_ref() }.clear_queued();
            self.dec_nr_running();
        }
        removed
    }

    /// Selects next thread to run — O(1) via RT bitmap or CFS head.
    ///
    /// GUARANTEE: 100-150 cycles in non-contended mode (DOC3 target).
    /// INVARIANT: called with preemption disabled.
    pub fn pick_next(&mut self) -> Option<NonNull<ThreadControlBlock>> {
        self.stats.picks_total.fetch_add(1, Ordering::Relaxed);

        // 1. Absolute priority: RT queue.
        if self.rt.count > 0 {
            self.stats.picks_rt.fetch_add(1, Ordering::Relaxed);
            return self.dequeue_highest_rt();
        }

        // 2. DEADLINE queue (EDF — earliest deadline first).
        // SAFETY: DL_QUEUES initialized by scheduler::init() step 8.
        let dl_candidate =
            unsafe { crate::scheduler::timer::deadline_timer::dl_pick_next(self.cpu.0 as usize) };
        if let Some(tcb) = dl_candidate {
            self.stats.picks_dl.fetch_add(1, Ordering::Relaxed);
            self.dec_nr_running();
            return Some(tcb);
        }

        // 3. CFS queue (normal / batch).
        if !self.cfs.tasks.is_empty() {
            self.stats.picks_cfs.fetch_add(1, Ordering::Relaxed);
            let tcb = self.cfs.dequeue_min()?;
            self.dec_nr_running();
            return Some(tcb);
        }

        // 4. Idle thread (always present — not counted in nr_running).
        self.stats.picks_idle.fetch_add(1, Ordering::Relaxed);
        self.idle_thread
    }

    /// Updates exponential load average (EMA, α = 1/8, unit * 1024).
    fn update_load_avg(&self, nr: u64) {
        let old = self.stats.load_avg.load(Ordering::Relaxed);
        let new_avg = (old * 7 + nr * 1024) >> 3;
        self.stats.load_avg.store(new_avg, Ordering::Relaxed);
    }

    /// The time that its threads have had: a new one starts from there.
    pub fn clock(&self) -> u64 {
        self.cfs.min_vruntime.load(Ordering::Acquire)
    }

    /// Returns number of active threads (RT + CFS) as `usize`.
    #[inline(always)]
    pub fn nr_running_usize(&self) -> usize {
        self.stats.nr_running.load(Ordering::Acquire) as usize
    }

    /// Sum of CFS weights of all threads in CFS queue (for timeslice).
    pub fn total_cfs_weight(&self) -> u64 {
        // SAFETY: a queued thread is alive.
        self.cfs.tasks.iter().map(|t| u64::from(unsafe { t.as_ref() }.priority.cfs_weight())).sum()
    }

    /// Takes out a program that waits here and may run on `cpu`: the one that would have waited the longest.
    pub fn take_for(&mut self, cpu: CpuId) -> Option<NonNull<ThreadControlBlock>> {
        let tcb = self.cfs.tasks.iter().rev().copied().find(|&task| {
            // SAFETY: a queued thread is alive.
            let thread = unsafe { task.as_ref() };
            // One that runs here may be in the queue for an instant, as it wakes.
            self.current != Some(task) && !thread.is_kthread() && thread.allowed_on(cpu)
        })?;
        self.remove(tcb).then_some(tcb)
    }

    /// Returns highest ready RT priority (O(1) via bitmap).
    /// Exposes `RtRunQueue::bitmap` outside module.
    #[inline(always)]
    pub fn rt_bitmap_highest_prio(&self) -> Option<u8> {
        if self.rt.count == 0 {
            return None;
        }
        self.rt.bitmap.find_highest_prio()
    }

    /// Dequeues highest priority RT thread and decrements `nr_running`.
    #[inline(always)]
    pub fn dequeue_highest_rt(&mut self) -> Option<NonNull<ThreadControlBlock>> {
        let tcb = self.rt.dequeue_highest()?;
        unsafe { tcb.as_ref() }.clear_queued();
        self.dec_nr_running();
        Some(tcb)
    }
}
