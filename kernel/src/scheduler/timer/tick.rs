// kernel/src/scheduler/timer/tick.rs
//
// ═══════════════════════════════════════════════════════════════════════════════
// Periodic tick — HZ=1000 (1ms per tick)
// ═══════════════════════════════════════════════════════════════════════════════
//
// Called from timer interrupt handler (IRQ0 or LAPIC timer).
// Performs, in order:
//   1. Update monotonic clock (statistics)
//   2. Update current thread vruntime (CFS)
//   3. CFS preemption check
//   4. RR quantum check
//   5. Fire expired hrtimers
//   6. Load balancing (every BALANCE_INTERVAL_TICKS ticks)
// ═══════════════════════════════════════════════════════════════════════════════

use super::hrtimer;
use crate::scheduler::core::preempt::MAX_CPUS;
use crate::scheduler::core::runqueue;
use crate::scheduler::core::task::{
    CpuId, SchedPolicy, ThreadControlBlock, SCHED_NEED_RESCHED_BIT,
};
use crate::scheduler::policies::{rr_tick, tick_check_preempt, timeslice_for};
use core::ptr::NonNull;
use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

// ─────────────────────────────────────────────────────────────────────────────
// Constants
// ─────────────────────────────────────────────────────────────────────────────

pub const HZ: u64 = 1000;
pub const TICK_NS: u64 = 1_000_000_000 / HZ;
const GI03_DEFERRED_TICK_INTERVAL: u64 = 10;

// Accumulated time on current CPU since last thread selection (per CPU).
static ELAPSED_NS: [AtomicU64; MAX_CPUS] =
    [const { AtomicU64::new(0) }; MAX_CPUS];

/// Last TCB pointer observed per CPU — allows detecting thread switch
/// and resetting ELAPSED_NS to zero to avoid charging previous thread's time
/// to the new one (BUG-FIX R).
static LAST_TCB_PTR: [AtomicUsize; MAX_CPUS] =
    [const { AtomicUsize::new(0) }; MAX_CPUS];

pub static TICK_COUNT: AtomicU64 = AtomicU64::new(0);
pub static TICK_PREEMPTIONS: AtomicU64 = AtomicU64::new(0);

// ─────────────────────────────────────────────────────────────────────────────
// Main tick handler
// ─────────────────────────────────────────────────────────────────────────────

/// Called on every timer tick on CPU `cpu_id` with current thread.
///
/// # Safety
/// Called from interrupt context (preemption implicitly disabled).
/// The `current` pointer must be valid.
#[no_mangle]
pub unsafe extern "C" fn scheduler_tick(cpu_id: u32, current: *mut ThreadControlBlock) {
    crate::arch::x86_64::smp::kernel_lock::must_be_alone();
    // Each processor ticks, and only the first one counts.
    let tick = if cpu_id == 0 { TICK_COUNT.fetch_add(1, Ordering::Relaxed) } else { 0 };

    let tcb = match NonNull::new(current) {
        Some(p) => &mut *p.as_ptr(),
        None => return,
    };

    // ── 1. CPU statistics (global instrumentation) ─────────────────────
    crate::scheduler::stats::per_cpu::inc_ticks(cpu_id as usize);

    // ── 2. Snapshot runqueue state & drain incoming migrations ───────────────
    let (ready_nr, tw, highest_rt_prio, has_dl_runnable) = {
        let rq = runqueue::run_queue(CpuId(cpu_id));
        (
            rq.nr_running_usize(),
            rq.total_cfs_weight(),
            rq.rt_bitmap_highest_prio(),
            crate::scheduler::timer::deadline_timer::dl_has_runnable(cpu_id as usize),
        )
    };

    // Accumulate elapsed time on this CPU.
    let cpu_idx = (cpu_id as usize).min(MAX_CPUS - 1);

    // BUG-FIX R: reset ELAPSED_NS to zero when a new thread is detected.
    let current_ptr = current as usize;
    if LAST_TCB_PTR[cpu_idx].load(Ordering::Relaxed) != current_ptr {
        ELAPSED_NS[cpu_idx].store(0, Ordering::Relaxed);
        LAST_TCB_PTR[cpu_idx].store(current_ptr, Ordering::Relaxed);
    }

    let elapsed = ELAPSED_NS[cpu_idx].fetch_add(TICK_NS, Ordering::Relaxed) + TICK_NS;
    crate::scheduler::core::switch::account_running_vruntime(cpu_idx, tcb);
    runqueue::run_queue(CpuId(cpu_id)).follow_running(tcb);

    let higher_rt_waiting = highest_rt_prio.is_some_and(|p| p < tcb.priority.0);
    let preempt_now = if tcb.is_idle() || tcb.policy == SchedPolicy::Idle {
        ready_nr > 0 || higher_rt_waiting || has_dl_runnable
    } else {
        match tcb.policy {
            SchedPolicy::Fifo => higher_rt_waiting || has_dl_runnable,
            SchedPolicy::RoundRobin => {
                higher_rt_waiting || has_dl_runnable || rr_tick(tcb, elapsed)
            }
            SchedPolicy::Deadline => {
                higher_rt_waiting
                    || crate::scheduler::policies::deadline::deadline_tick(tcb, elapsed)
            }
            SchedPolicy::Normal | SchedPolicy::Batch => {
                let nr = ready_nr.saturating_add(1);
                let full_tw = tw.saturating_add(tcb.priority.cfs_weight() as u64);
                let slice = timeslice_for(tcb, nr, full_tw);
                highest_rt_prio.is_some()
                    || has_dl_runnable
                    || tick_check_preempt(tcb, elapsed, slice, nr)
            }
            SchedPolicy::Idle => unreachable!(),
        }
    };

    if preempt_now {
        tcb.sched_state
            .fetch_or(SCHED_NEED_RESCHED_BIT, Ordering::Release);
        ELAPSED_NS[cpu_idx].store(0, Ordering::Relaxed);
        TICK_PREEMPTIONS.fetch_add(1, Ordering::Relaxed);
    }

    // Now and then, at different times: nobody is moved twice in a row.
    const BALANCE_TICKS: u64 = 64;
    let own_ticks = crate::scheduler::stats::per_cpu::ticks(cpu_id as usize);
    if (own_ticks + 7 * u64::from(cpu_id)) % BALANCE_TICKS == 0 {
        // SAFETY: an interrupt of the clock has the lock of the kernel, and no queue is locked here.
        unsafe { crate::scheduler::smp::placement::take_from_the_busiest(2) };
    }

    // ── 5. Hrtimers ───────────────────────────────────────────────────────
    hrtimer::fire_expired(cpu_id as usize);

    // ── 5b. Deadline miss check (BUG-FIX D) ──────────────────────────────
    // Before this fix, dl_tick() was never called: SCHED_DEADLINE threads
    // never detected their deadline misses.
    crate::scheduler::timer::deadline_timer::dl_tick(cpu_id as usize);

    // ── 5c. GI-03 maintenance (BSP, 100 Hz) + Kernel A SSR heartbeat (50 Hz / 20 ms — P5.1) ──
    // IRQ watchdog + drainage of IOMMU faults outside dedicated hardware ISR.
    if cpu_id == 0 && tick.is_multiple_of(GI03_DEFERRED_TICK_INTERVAL) {
        crate::arch::x86_64::irq::watchdog::watchdog_tick();
        crate::drivers::iommu::fault_handler::process_iommu_faults();
    }
    if cpu_id == 0 && tick.is_multiple_of(20) {
        let _ = crate::exophoenix::ssr::bump_kernel_a_heartbeat();
        crate::security::exonmi::ping();
    }
}

/// Initializes tick subsystem for `nr_cpus` CPUs.
///
/// # Safety
/// Called once from `scheduler::init()`.
pub unsafe fn init(_nr_cpus: usize) {
    TICK_COUNT.store(0, Ordering::Relaxed);
    TICK_PREEMPTIONS.store(0, Ordering::Relaxed);
}

/// Resets local tick counters of an AP CPU before publication.
#[inline]
pub fn reset_tick_counters(cpu_id: usize) {
    let idx = cpu_id.min(MAX_CPUS - 1);
    ELAPSED_NS[idx].store(0, Ordering::Relaxed);
    LAST_TCB_PTR[idx].store(0, Ordering::Relaxed);
}
