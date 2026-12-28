// kernel/src/scheduler/timer/tick.rs
//
// ═══════════════════════════════════════════════════════════════════════════════
// Periodic tick — HZ=1000 (1ms per tick)
// ═══════════════════════════════════════════════════════════════════════════════
//
// Called by the interrupt of the clock, in two parts:
//   1. `own_tick`: what a processor does by itself, whoever is in the kernel. The time of its
//      thread, and whether something is left to do.
//   2. `rest_of_tick`: threads that wake, threads that move from a processor to another one,
//      devices. Alone in the kernel, and only now and then.
// ═══════════════════════════════════════════════════════════════════════════════

use super::hrtimer;
use crate::scheduler::core::preempt::MAX_CPUS;
use crate::scheduler::core::runqueue;
use crate::scheduler::core::task::{
    CpuId, SchedPolicy, ThreadControlBlock, SCHED_NEED_RESCHED_BIT,
};
use crate::scheduler::policies::{rr_tick, tick_check_preempt, timeslice_for};
use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

// ─────────────────────────────────────────────────────────────────────────────
// Constants
// ─────────────────────────────────────────────────────────────────────────────

pub const HZ: u64 = 1000;
pub const TICK_NS: u64 = 1_000_000_000 / HZ;
const GI03_DEFERRED_TICK_INTERVAL: u64 = 10;
/// 50 Hz.
const HEARTBEAT_TICKS: u64 = 20;

// Accumulated time on current CPU since last thread selection (per CPU).
static ELAPSED_NS: [AtomicU64; MAX_CPUS] =
    [const { AtomicU64::new(0) }; MAX_CPUS];

/// Last TCB pointer observed per CPU — allows detecting thread switch
/// and resetting ELAPSED_NS to zero to avoid charging previous thread's time
/// to the new one (BUG-FIX R).
static LAST_TCB_PTR: [AtomicUsize; MAX_CPUS] =
    [const { AtomicUsize::new(0) }; MAX_CPUS];

static TICK_COUNT: AtomicU64 = AtomicU64::new(0);

// ─────────────────────────────────────────────────────────────────────────────
// Main tick handler
// ─────────────────────────────────────────────────────────────────────────────

/// What a tick has left to do, alone in the kernel. See [`rest_of_tick`].
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub struct Rest {
    timers: bool,
    balance: bool,
    devices: bool,
}

impl Rest {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

/// Called on every timer tick on CPU `cpu_id` with current thread, that is told if another one must run. Others may be in
/// the kernel: this touches the thread that runs here, the counters of this processor, and its queue and timers under their
/// own locks.
///
/// # Safety
/// Called from interrupt context, on the processor `cpu_id`. The `current` pointer must be valid.
pub unsafe fn own_tick(cpu_id: u32, current: *const ThreadControlBlock) -> Rest {
    // Each processor ticks, and only the first one counts.
    let tick = if cpu_id == 0 { TICK_COUNT.fetch_add(1, Ordering::Relaxed) } else { 1 };
    // SAFETY: contract of this function; the current thread is alive.
    let Some(tcb) = (unsafe { current.as_ref() }) else { return Rest::default() };
    crate::scheduler::stats::per_cpu::inc_ticks(cpu_id as usize);

    // Accumulate elapsed time on this CPU.
    let cpu_idx = (cpu_id as usize).min(MAX_CPUS - 1);

    // BUG-FIX R: reset ELAPSED_NS to zero when a new thread is detected.
    let current_ptr = current as usize;
    if LAST_TCB_PTR[cpu_idx].load(Ordering::Relaxed) != current_ptr {
        ELAPSED_NS[cpu_idx].store(0, Ordering::Relaxed);
        LAST_TCB_PTR[cpu_idx].store(current_ptr, Ordering::Relaxed);
    }
    let elapsed = ELAPSED_NS[cpu_idx].fetch_add(TICK_NS, Ordering::Relaxed) + TICK_NS;

    let preempts = {
        // Whoever changes the policy or the priority of a thread has the queue of its processor too.
        // SAFETY: the queue of this processor, that nobody here has locked: interrupts are off as long as it is.
        let queue = unsafe { runqueue::run_queue(CpuId(cpu_id)) };
        crate::scheduler::core::switch::account_running_vruntime(cpu_idx, tcb);
        queue.follow_running(tcb);
        let (ready_nr, highest_rt_prio) = (queue.nr_running_usize(), queue.rt_bitmap_highest_prio());
        let higher_rt_waiting = highest_rt_prio.is_some_and(|p| p < tcb.priority.0);
        if tcb.is_idle() {
            ready_nr > 0
        } else {
            match tcb.policy {
                SchedPolicy::Fifo => higher_rt_waiting,
                SchedPolicy::RoundRobin => higher_rt_waiting || rr_tick(tcb, elapsed),
                SchedPolicy::Normal | SchedPolicy::Batch | SchedPolicy::Idle => {
                    let nr = ready_nr.saturating_add(1);
                    let full_tw = queue.total_cfs_weight().saturating_add(u64::from(tcb.weight()));
                    let slice = timeslice_for(tcb, nr, full_tw);
                    highest_rt_prio.is_some() || tick_check_preempt(tcb, elapsed, slice, nr)
                }
            }
        }
    };
    if preempts {
        tcb.sched_state
            .fetch_or(SCHED_NEED_RESCHED_BIT, Ordering::Release);
        ELAPSED_NS[cpu_idx].store(0, Ordering::Relaxed);
    }

    if cpu_id == 0 && tick.is_multiple_of(HEARTBEAT_TICKS) {
        let _ = crate::exophoenix::ssr::bump_kernel_a_heartbeat();
        crate::security::exonmi::ping();
    }
    if cpu_id == 0 {
        crate::exophoenix::golden_mirror::look_at_one_page();
    }
    // Now and then, at different times: nobody is moved twice in a row.
    const BALANCE_TICKS: u64 = 64;
    let own_ticks = crate::scheduler::stats::per_cpu::ticks(cpu_id as usize);
    let is_time = (own_ticks + 7 * u64::from(cpu_id)) % BALANCE_TICKS == 0;
    Rest {
        timers: hrtimer::has_expired(cpu_id as usize),
        balance: is_time && runqueue::most_waiting_elsewhere(CpuId(cpu_id)) > runqueue::waiting(CpuId(cpu_id)),
        devices: cpu_id == 0 && tick.is_multiple_of(GI03_DEFERRED_TICK_INTERVAL),
    }
}

/// The rest of a tick.
///
/// # Safety
/// As for [`own_tick`], and the processor is alone in the kernel.
#[inline(never)]
pub unsafe fn rest_of_tick(cpu_id: u32, rest: Rest) {
    crate::arch::x86_64::smp::kernel_lock::must_be_alone();
    if rest.balance {
        // SAFETY: contract of this function; no queue is locked here.
        unsafe { crate::scheduler::smp::placement::take_from_the_busiest(2) };
    }
    if rest.timers {
        hrtimer::fire_expired(cpu_id as usize);
    }
    // IRQ watchdog + drainage of IOMMU faults outside dedicated hardware ISR.
    if rest.devices {
        crate::arch::x86_64::irq::watchdog::watchdog_tick();
        crate::drivers::iommu::fault_handler::process_iommu_faults();
    }
}

/// Resets local tick counters of an AP CPU before publication.
#[inline]
pub fn reset_tick_counters(cpu_id: usize) {
    let idx = cpu_id.min(MAX_CPUS - 1);
    ELAPSED_NS[idx].store(0, Ordering::Relaxed);
    LAST_TCB_PTR[idx].store(0, Ordering::Relaxed);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scheduler::core::task::{test_thread, Priority, TaskState};
    use alloc::boxed::Box;
    use core::ptr::NonNull;

    const CPU: u32 = 2;

    fn thread(policy: SchedPolicy, priority: u8) -> &'static ThreadControlBlock {
        let thread = Box::leak(Box::new(test_thread()));
        (thread.policy, thread.priority) = (policy, Priority(priority));
        thread.set_state(TaskState::Runnable);
        thread
    }

    /// Ticks until the thread has to leave its processor, `most` at most.
    fn turn(running: &ThreadControlBlock, most: u32) -> Option<u32> {
        // SAFETY: a thread that is never freed, and a processor that only this test uses.
        let turn = (1..=most).find(|_| unsafe { own_tick(CPU, running) }.balance || running.need_resched());
        running.sched_state.fetch_and(!SCHED_NEED_RESCHED_BIT, Ordering::Release);
        turn
    }

    /// Without the kernel: a thread that is alone keeps its processor, one that is not leaves it in time, and the others
    /// know who waits.
    #[test]
    fn a_processor_ends_the_turn_of_its_thread_by_itself() {
        static ONCE: spin::Once = spin::Once::new();
        ONCE.call_once(|| runqueue::init_percpu(CPU as usize + 1));
        // SAFETY: made above.
        let queue = || unsafe { runqueue::run_queue(CpuId(CPU)) };
        let running = thread(SchedPolicy::Normal, 120);
        assert_eq!(turn(running, 500), None);
        assert_eq!((runqueue::waiting(CpuId(CPU)), runqueue::most_waiting_elsewhere(CpuId(0))), (0, 0));

        let waiting = NonNull::from(thread(SchedPolicy::Normal, 120));
        assert!(queue().enqueue(waiting));
        assert_eq!((runqueue::waiting(CpuId(CPU)), runqueue::most_waiting_elsewhere(CpuId(0))), (1, 1));
        assert_eq!(runqueue::most_waiting_elsewhere(CpuId(CPU)), 0, "its own ones are not elsewhere");
        assert!(turn(running, 50).is_some());
        assert!(queue().remove(waiting));
        assert_eq!(runqueue::waiting(CpuId(CPU)), 0);

        // A thread in real time does not wait for a turn to end.
        let urgent = NonNull::from(thread(SchedPolicy::Fifo, 10));
        assert!(queue().enqueue(urgent));
        assert_eq!(turn(running, 5), Some(1));
        assert_eq!(turn(thread(SchedPolicy::Fifo, 5), 50), None, "unless the one that runs is more urgent");
        assert!(queue().remove(urgent));
    }
}
