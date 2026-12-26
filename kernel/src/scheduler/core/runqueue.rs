// kernel/src/scheduler/core/runqueue.rs
//
// ═══════════════════════════════════════════════════════════════════════════════
// Per-CPU RUN QUEUE — 3 queues (RT / Normal / Idle) (Exo-OS Scheduler · Layer 1)
// ═══════════════════════════════════════════════════════════════════════════════
//
// Architecture:
//   • RT queue:     100-bit bitmap (levels 0–99), O(1) via bit-scan
//   • Normal queue: CFS min-heap (red-black tree simulated by in-place sorted
//                   array)
//   • Idle queue:   single thread (the per-CPU idle_thread)
//
// RULES:
//   • NO-ALLOC after boot: every queue has room for all the threads the system
//     may have (`max_threads`), so that adding a thread never fails: a thread
//     that does not fit would be lost for ever
//   • Run queue is protected by an IRQ-safe spinlock (IrqGuard)
//   • Instrumentation: atomic counters for pick_next latency tracking
//
// LOCK ORDERING (regle_bonus.md): Memory locks -> Scheduler locks
// ═══════════════════════════════════════════════════════════════════════════════

use super::preempt::{IrqGuard, MAX_CPUS};
use crate::scheduler::policies::cfs::CFS_WAKEUP_PREEMPT_NS;
use super::task::{CpuId, SchedPolicy, TaskState, ThreadControlBlock};
use alloc::vec::Vec;
use core::mem::MaybeUninit;
use core::ops::{Deref, DerefMut};
use core::ptr::NonNull;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

// ─────────────────────────────────────────────────────────────────────────────
// Constants
// ─────────────────────────────────────────────────────────────────────────────

/// Number of threads that the system may have, from the size of the memory: one for 128 KiB.
/// The creation of threads stops there, and each queue has that much room.
pub fn max_threads() -> usize {
    (crate::memory::physical::stats::total_pages() / 32).clamp(1024, 16384)
}

/// Number of RT levels (priorities 0–99).
pub const RT_LEVELS: usize = 100;
/// RT Round-Robin timeslice (ms).
pub const RR_TIMESLICE_MS: u64 = 10;
/// Minimal CFS granularity (µs).
pub const CFS_MIN_GRANULARITY_US: u64 = 750;
/// Target CFS latency (ms).
pub const CFS_TARGET_LATENCY_MS: u64 = 6;
/// Time that a new thread is supposed to have run already.
const NEW_THREAD_DEBIT_NS: u64 = CFS_TARGET_LATENCY_MS * 1_000_000;

// ─────────────────────────────────────────────────────────────────────────────
// RtBitmap — O(1) find_first_set for 100 RT levels
// ─────────────────────────────────────────────────────────────────────────────

/// 128-bit bitmap for 100 RT priority levels.
/// Bit N = 1 -> at least one thread of priority N is ready.
#[derive(Default)]
#[repr(C)]
struct RtBitmap {
    bits: [u64; 2], // 128 bits -> covers 100 levels with margin
}

impl RtBitmap {
    #[inline(always)]
    fn set(&mut self, prio: u8) {
        debug_assert!((prio as usize) < RT_LEVELS);
        let word = prio as usize / 64;
        let bit = prio as usize % 64;
        self.bits[word] |= 1u64 << bit;
    }

    #[inline(always)]
    fn clear(&mut self, prio: u8) {
        let word = prio as usize / 64;
        let bit = prio as usize % 64;
        self.bits[word] &= !(1u64 << bit);
    }

    /// Returns highest priority (lowest value) ready.
    /// O(1) via leading/trailing zeros instruction.
    #[inline(always)]
    fn find_highest_prio(&self) -> Option<u8> {
        if self.bits[0] != 0 {
            Some(self.bits[0].trailing_zeros() as u8)
        } else if self.bits[1] != 0 {
            Some(64 + self.bits[1].trailing_zeros() as u8)
        } else {
            None
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// RT Run Queue — per priority level, doubly linked (static indices)
// ─────────────────────────────────────────────────────────────────────────────

/// A slot in the RT queue (stores a TCB pointer + doubly-linked link).
struct RtEntry {
    tcb: Option<NonNull<ThreadControlBlock>>,
    next: u16, // next index in array (0xFFFF = end)
    prev: u16, // previous index
}

const RT_QUEUE_NONE: u16 = 0xFFFF;

/// Complete RT queue: 100 heads + entry pool.
struct RtRunQueue {
    /// Head of each level (index in `entries`, RT_QUEUE_NONE if empty).
    heads: [u16; RT_LEVELS],
    /// Doubly-linked entry pool.
    entries: Vec<RtEntry>,
    /// Next free slot in entries.
    free_head: u16,
    /// Bitmap of non-empty levels.
    bitmap: RtBitmap,
    /// Total number of ready RT threads.
    count: u32,
}

impl RtRunQueue {
    fn new(capacity: usize) -> Self {
        // Free list: 0 -> 1 -> 2 -> ... -> capacity-1 -> NONE
        let mut entries: Vec<RtEntry> = (1..=capacity)
            .map(|next| RtEntry { tcb: None, next: next as u16, prev: RT_QUEUE_NONE })
            .collect();
        entries[capacity - 1].next = RT_QUEUE_NONE;
        Self {
            heads: [RT_QUEUE_NONE; RT_LEVELS],
            entries,
            free_head: 0,
            bitmap: RtBitmap::default(),
            count: 0,
        }
    }

    /// Enqueues an RT thread at the end of its priority queue (FIFO within level).
    fn enqueue(&mut self, tcb: NonNull<ThreadControlBlock>) -> bool {
        // SAFETY: tcb is a valid NonNull<ThreadControlBlock> supplied by
        // pick_next / enqueue — run queue is the sole owner.
        // Preemption is disabled (PerCpuRunQueue invariant).
        let raw_prio = unsafe { tcb.as_ref() }.priority.0 as usize;
        let prio = raw_prio.min(RT_LEVELS - 1);
        debug_assert!(raw_prio < RT_LEVELS, "RT priority >= RT_LEVELS clamped");

        let slot = self.alloc_slot();
        let Some(slot_idx) = slot else {
            return false;
        };

        self.entries[slot_idx].tcb = Some(tcb);
        self.entries[slot_idx].next = RT_QUEUE_NONE;

        // Add to end of level list (FIFO = Round-Robin fairness).
        let head = self.heads[prio];
        if head == RT_QUEUE_NONE {
            self.entries[slot_idx].prev = RT_QUEUE_NONE;
            self.heads[prio] = slot_idx as u16;
        } else {
            // Find tail.
            let mut cur = head;
            loop {
                let nxt = self.entries[cur as usize].next;
                if nxt == RT_QUEUE_NONE {
                    break;
                }
                cur = nxt;
            }
            self.entries[cur as usize].next = slot_idx as u16;
            self.entries[slot_idx].prev = cur;
        }

        self.bitmap.set(prio as u8);
        self.count += 1;
        true
    }

    /// Dequeues and returns highest priority thread (O(1) via bitmap).
    fn dequeue_highest(&mut self) -> Option<NonNull<ThreadControlBlock>> {
        let prio = self.bitmap.find_highest_prio()? as usize;
        let slot_idx = self.heads[prio] as usize;
        let tcb = self.entries[slot_idx].tcb.take()?;

        // Advance list head.
        let next = self.entries[slot_idx].next;
        self.heads[prio] = next;
        if next != RT_QUEUE_NONE {
            self.entries[next as usize].prev = RT_QUEUE_NONE;
        } else {
            // Empty level -> clear bit.
            self.bitmap.clear(prio as u8);
        }

        self.free_slot(slot_idx);
        self.count -= 1;
        Some(tcb)
    }

    fn alloc_slot(&mut self) -> Option<usize> {
        if self.free_head == RT_QUEUE_NONE {
            return None;
        }
        let idx = self.free_head as usize;
        self.free_head = self.entries[idx].next;
        self.entries[idx].next = RT_QUEUE_NONE;
        self.entries[idx].prev = RT_QUEUE_NONE;
        Some(idx)
    }

    fn free_slot(&mut self, idx: usize) {
        self.entries[idx].tcb = None;
        self.entries[idx].next = self.free_head;
        self.free_head = idx as u16;
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// CFS Run Queue — array sorted by vruntime (O(n) insertion, O(1) pick)
//
// An array of TCB pointers sorted by ascending vruntime (index 0 = smallest).
// O(n) insertion is acceptable because pick_next_task is O(1) (priority).
// ─────────────────────────────────────────────────────────────────────────────

struct CfsRunQueue {
    /// Array of TCB pointers sorted by ascending vruntime.
    /// Never grows past the capacity it got at boot.
    tasks: Vec<NonNull<ThreadControlBlock>>,
    /// Weight sum for timeslice calculation.
    weight_sum: u64,
    /// Current minimum vruntime (CFS base value).
    min_vruntime: AtomicU64,
    /// Of those that have woken since the last choice, the one that has had the least. It may have left the queue
    /// since: to be looked for there before anything else.
    woken: Option<NonNull<ThreadControlBlock>>,
}

impl CfsRunQueue {
    fn new(capacity: usize) -> Self {
        Self {
            tasks: Vec::with_capacity(capacity),
            weight_sum: 0,
            min_vruntime: AtomicU64::new(0),
            woken: None,
        }
    }

    /// Enqueues a CFS thread maintaining vruntime sorting.
    /// O(log n) bisection insertion + O(n) shift in worst case.
    fn enqueue(&mut self, tcb: NonNull<ThreadControlBlock>) -> bool {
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
    fn dequeue_min(&mut self) -> Option<NonNull<ThreadControlBlock>> {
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
    fn remove(&mut self, target: NonNull<ThreadControlBlock>) -> bool {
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

    /// Calculates timeslice allocated to a given thread (CFS targeting).
    fn timeslice_ns(&self, weight: u32) -> u64 {
        if self.tasks.is_empty() || self.weight_sum == 0 {
            return CFS_TARGET_LATENCY_MS * 1_000_000 / (self.tasks.len().max(1) as u64);
        }
        let target_ns = CFS_TARGET_LATENCY_MS * 1_000_000;
        let slice = target_ns * weight as u64 / self.weight_sum;
        slice.max(CFS_MIN_GRANULARITY_US * 1000)
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// PerCpuRunQueue — aggregation of 3 queues for 1 CPU
// ─────────────────────────────────────────────────────────────────────────────

/// Run queue statistics (instrumentation).
#[repr(C)]
pub struct RunQueueStats {
    /// Total calls to pick_next_task().
    pub picks_total: AtomicU64,
    /// pick_next calls returning RT.
    pub picks_rt: AtomicU64,
    /// pick_next calls returning CFS.
    pub picks_cfs: AtomicU64,
    /// pick_next calls returning Deadline.
    pub picks_dl: AtomicU64,
    /// pick_next calls returning idle.
    pub picks_idle: AtomicU64,
    /// Number of runnable threads (snapshot).
    pub nr_running: AtomicU32,
    /// Normalized load * 1024 (load average).
    pub load_avg: AtomicU64,
    /// Timestamp of last SMP rebalancing (ns).
    pub last_balance_ns: AtomicU64,
}

impl RunQueueStats {
    const fn new() -> Self {
        Self {
            picks_total: AtomicU64::new(0),
            picks_rt: AtomicU64::new(0),
            picks_cfs: AtomicU64::new(0),
            picks_dl: AtomicU64::new(0),
            picks_idle: AtomicU64::new(0),
            nr_running: AtomicU32::new(0),
            load_avg: AtomicU64::new(0),
            last_balance_ns: AtomicU64::new(0),
        }
    }
}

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
    rt: RtRunQueue,
    /// CFS queue (fair scheduling).
    cfs: CfsRunQueue,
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
            .fetch_or(super::task::SCHED_IDLE_BIT, Ordering::Relaxed);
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

    /// Returns number of running threads (RT + CFS).
    #[inline(always)]
    pub fn nr_running(&self) -> u32 {
        self.stats.nr_running.load(Ordering::Relaxed)
    }

    /// Computes timeslice for current thread (CFS).
    pub fn timeslice_for(&self, tcb: NonNull<ThreadControlBlock>) -> u64 {
        // SAFETY: tcb is a valid NonNull, called with preemption disabled.
        let weight = unsafe { tcb.as_ref() }.priority.cfs_weight();
        self.cfs.timeslice_ns(weight)
    }

    /// Updates exponential load average (EMA, α = 1/8, unit * 1024).
    fn update_load_avg(&self, nr: u64) {
        let old = self.stats.load_avg.load(Ordering::Relaxed);
        let new_avg = (old * 7 + nr * 1024) >> 3;
        self.stats.load_avg.store(new_avg, Ordering::Relaxed);
    }

    /// Advances run queue clock (called by tick).
    #[inline(always)]
    pub fn advance_clock(&mut self, delta_ns: u64) {
        self.clock_task_ns = self.clock_task_ns.wrapping_add(delta_ns);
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

    /// Highest RT priority currently in RT queue (0 = none).
    /// Returns 0 if RT queue is empty.
    pub fn rt_highest_prio(&self) -> u8 {
        if self.rt.count == 0 {
            return 0;
        }
        self.rt.bitmap.find_highest_prio().unwrap_or(0)
    }

    /// Peeks (without dequeuing) 2nd CFS thread sorted by vruntime.
    /// Used by ai_guided::maybe_prefer() for lightweight comparison.
    pub fn cfs_peek_second(&self) -> Option<NonNull<ThreadControlBlock>> {
        self.cfs.tasks.get(1).copied()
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

// ─────────────────────────────────────────────────────────────────────────────
// Global run queue array — 1 per CPU, protected by per-CPU IRQ-safe spinlocks
// ─────────────────────────────────────────────────────────────────────────────

static mut PER_CPU_RQ: [MaybeUninit<PerCpuRunQueue>; MAX_CPUS] = {
    // SAFETY: MaybeUninit::uninit() is valid for uninitialized storage.
    unsafe { MaybeUninit::uninit().assume_init() }
};
#[repr(C, align(64))]
struct RqSpinLock(AtomicBool, [u8; 63]);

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

#[cfg(test)]
mod tests {
    use super::super::task::test_thread;
    use super::*;
    use alloc::boxed::Box;

    /// Every thread that may exist finds its place, whatever its policy, and comes out once.
    #[test]
    fn no_thread_is_lost_when_all_of_them_are_ready() {
        for policy in [SchedPolicy::Normal, SchedPolicy::RoundRobin] {
            let mut queue = PerCpuRunQueue::new(CpuId(0));
            let threads: Vec<_> = (0..max_threads())
                .map(|i| {
                    let mut thread = Box::new(test_thread());
                    thread.policy = policy;
                    if policy == SchedPolicy::RoundRobin {
                        thread.priority = super::super::task::Priority(i as u8 % 100);
                    }
                    thread.vruntime.store((i as u64 * 7919) % 1000, Ordering::Relaxed);
                    thread.set_state(TaskState::Runnable);
                    NonNull::from(Box::leak(thread))
                })
                .collect();
            for &thread in &threads {
                assert!(queue.enqueue(thread));
                assert!(!queue.enqueue(thread), "queued twice");
            }
            assert_eq!(queue.nr_running_usize(), threads.len());
            assert!(queue.remove(threads[500]) && !queue.remove(threads[500]));
            // SAFETY: leaked above.
            let queued = |t: &NonNull<ThreadControlBlock>| unsafe { t.as_ref() }.is_queued();
            for _ in 1..threads.len() {
                assert!(!queued(&match policy {
                    SchedPolicy::Normal => queue.cfs.dequeue_min().unwrap(),
                    _ => queue.dequeue_highest_rt().unwrap(),
                }));
            }
            assert!(queue.cfs.tasks.is_empty() && queue.rt.count == 0 && queue.cfs.weight_sum == 0);
            assert!(!threads.iter().any(queued));
        }
    }

    const MS: u64 = 1_000_000;

    fn thread_that_has_run(ns: u64) -> &'static ThreadControlBlock {
        let thread = Box::leak(Box::new(test_thread()));
        thread.vruntime.store(ns, Ordering::Relaxed);
        thread.set_state(TaskState::Runnable);
        thread
    }

    fn time_of(thread: &ThreadControlBlock) -> u64 {
        thread.vruntime.load(Ordering::Relaxed)
    }

    /// Each processor counts the time from its own start: what a program has used on one says nothing
    /// on another.
    #[test]
    fn a_child_of_an_old_program_does_not_wait_for_the_others_to_get_as_old() {
        let mut queue = PerCpuRunQueue::new(CpuId(1));
        let young = thread_that_has_run(5 * MS);
        let child = thread_that_has_run(3_600_000 * MS);
        assert!(queue.enqueue(young.into()) && queue.enqueue_new(child.into(), None));
        assert_eq!(queue.cfs.dequeue_min(), Some(young.into()));
        assert!(time_of(child) <= 5 * MS + 2 * NEW_THREAD_DEBIT_NS, "{}", time_of(child));
        // On the processor of its parent, it starts after it.
        let parent = thread_that_has_run(9 * MS);
        let child = thread_that_has_run(0);
        assert!(queue.enqueue_new(child.into(), Some(parent)));
        assert!(time_of(child) > time_of(parent));
    }

    #[test]
    fn a_new_program_shares_with_one_that_has_been_alone_for_long() {
        let mut queue = PerCpuRunQueue::new(CpuId(1));
        let old = thread_that_has_run(MS);
        assert!(queue.enqueue(old.into()));
        assert_eq!(queue.cfs.dequeue_min(), Some(old.into()));
        old.vruntime.store(3_600_000 * MS, Ordering::Relaxed);
        queue.follow_running(old);
        for new in [thread_that_has_run(0), thread_that_has_run(MS)] {
            assert!(queue.enqueue(new.into()));
            assert!(time_of(old) - time_of(new) <= CFS_TARGET_LATENCY_MS * MS, "{}", time_of(new));
        }
        // The clock never goes back, and never passes somebody who waits.
        queue.follow_running(thread_that_has_run(MS));
        queue.follow_running(thread_that_has_run(9_000_000 * MS));
        let last = thread_that_has_run(0);
        assert!(queue.enqueue(last.into()));
        assert!(time_of(last).abs_diff(time_of(old)) <= CFS_TARGET_LATENCY_MS * MS);
    }

    #[test]
    fn one_that_wakes_runs_next_unless_it_has_had_more() {
        let mut queue = PerCpuRunQueue::new(CpuId(1));
        let endless = [thread_that_has_run(10 * MS), thread_that_has_run(11 * MS)];
        assert!(endless.iter().all(|&thread| queue.enqueue(thread.into())));
        // It has just been answered, and has had a little more than the others.
        let answered = thread_that_has_run(10 * MS + CFS_WAKEUP_PREEMPT_NS);
        assert!(queue.enqueue_woken(answered.into()));
        assert_eq!(queue.cfs.dequeue_min(), Some(answered.into()));
        // The clock is still that of those who wait.
        assert_eq!(queue.cfs.min_vruntime.load(Ordering::Relaxed), 10 * MS);
        // It does this again and again: no more than a millisecond ahead.
        answered.advance_vruntime(1, answered.priority.cfs_weight());
        assert!(queue.enqueue_woken(answered.into()));
        for next in [endless[0], endless[1], answered] {
            assert_eq!(queue.cfs.dequeue_min(), Some(next.into()));
        }
        // Two of them at once: the one that does little is not kept behind the one that never stops.
        let (greedy, quiet) = (thread_that_has_run(11 * MS), thread_that_has_run(10 * MS + 5));
        for order in [[quiet, greedy], [greedy, quiet]] {
            assert!(queue.enqueue(endless[0].into()) && order.iter().all(|&thread| queue.enqueue_woken(thread.into())));
            assert_eq!(queue.cfs.dequeue_min(), Some(quiet.into()));
            for next in [endless[0], greedy] {
                assert_eq!(queue.cfs.dequeue_min(), Some(next.into()));
            }
        }
        // One that leaves the queue is not looked for any more.
        let gone = thread_that_has_run(0);
        assert!(queue.enqueue(endless[0].into()) && queue.enqueue_woken(gone.into()) && queue.remove(gone.into()));
        assert_eq!((queue.cfs.woken, queue.cfs.dequeue_min()), (None, Some(endless[0].into())));
        assert_eq!((queue.cfs.weight_sum, queue.cfs.dequeue_min()), (0, None));
    }

    /// Whoever wakes first must not get more than the others: they would wait behind it for nothing.
    #[test]
    fn those_that_have_slept_all_get_the_same_advance() {
        let mut queue = PerCpuRunQueue::new(CpuId(1));
        let running = thread_that_has_run(3_600_000 * MS);
        queue.follow_running(running);
        let sleepers = [0; 5].map(thread_that_has_run);
        for sleeper in sleepers {
            assert!(queue.enqueue_woken(sleeper.into()));
        }
        assert!(sleepers.iter().all(|sleeper| time_of(sleeper) == time_of(sleepers[0])));
        assert_eq!(time_of(running) - time_of(sleepers[0]), CFS_TARGET_LATENCY_MS * MS / 2);
    }

    /// A program asks and is answered without end, another one only computes: both have the same time.
    #[test]
    fn waking_all_the_time_gives_no_more_time() {
        const QUESTION: u64 = 10_000;
        let mut queue = PerCpuRunQueue::new(CpuId(1));
        let (asks, computes) = (thread_that_has_run(0), thread_that_has_run(0));
        assert!(queue.enqueue(asks.into()) && queue.enqueue(computes.into()));
        let (mut asked, mut computed) = (0, 0);
        while asked + computed < 1000 * MS {
            if queue.cfs.dequeue_min() == Some(computes.into()) {
                computes.advance_vruntime(MS, computes.priority.cfs_weight());
                computed += MS;
                assert!(queue.enqueue(computes.into()));
            } else {
                asks.advance_vruntime(QUESTION, asks.priority.cfs_weight());
                asked += QUESTION;
                assert!(queue.enqueue_woken(asks.into()));
            }
        }
        assert!(computed.abs_diff(asked) < 10 * MS, "{computed} ns against {asked}");
    }

    #[test]
    fn only_a_program_that_waits_and_may_move_is_taken() {
        let mut queue = PerCpuRunQueue::new(CpuId(1));
        let programs = [1, 2, 3, 4].map(|ms| thread_that_has_run(ms * MS));
        for (thread, cpus) in programs.iter().zip([0b1111, 0b1111, 0b0010, 0b1111u64]) {
            thread.cpu_affinity.store(cpus, Ordering::Relaxed);
            assert!(queue.enqueue((*thread).into()));
        }
        // As it falls asleep, and is woken before it has left.
        queue.current = Some(programs[3].into());
        assert_eq!(queue.take_for(CpuId(2)), Some(programs[1].into()));
        assert_eq!(queue.take_for(CpuId(2)), Some(programs[0].into()));
        assert_eq!((queue.take_for(CpuId(2)), queue.nr_running_usize()), (None, 2));
        assert!(!programs[1].is_queued() && programs[2].is_queued());
    }
}
