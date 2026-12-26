// kernel/src/scheduler/policies/deadline.rs
//
// ═══════════════════════════════════════════════════════════════════════════════
// SCHED_DEADLINE policy — EDF (Earliest Deadline First)
// ═══════════════════════════════════════════════════════════════════════════════
//
// SCHED_DEADLINE is a strict real-time policy based on EDF.
// Each configured thread specifies:
//   runtime_ns  — execution budget per period
//   deadline_ns — relative deadline from activation
//   period_ns   — reactivation period
//
// Admission test: Σ(runtime_i / period_i) ≤ 1.0
// If test fails, `admit_thread()` returns `Err(AdmissionDenied)`.
//
// Schedulability: on each wakeup, `deadline_abs = now + deadline_ns`.
// The EDF run queue sorts by increasing `deadline_abs`.
// ═══════════════════════════════════════════════════════════════════════════════

use crate::scheduler::core::task::{SchedPolicy, ThreadControlBlock};
use crate::scheduler::timer::clock::monotonic_ns;
use core::sync::atomic::{AtomicU64, Ordering};

// ─────────────────────────────────────────────────────────────────────────────
// Admission accounting
// ─────────────────────────────────────────────────────────────────────────────

/// Detected deadline misses.
pub static DEADLINE_MISSES: AtomicU64 = AtomicU64::new(0);

// ─────────────────────────────────────────────────────────────────────────────
// Absolute deadline management
// ─────────────────────────────────────────────────────────────────────────────

/// Recalculates `deadline_abs` and replenishes `dl_remaining` when the thread's
/// current period has elapsed (or on initial activation).
///
/// If the thread wakes within an active period (`now < deadline_abs`), the
/// existing deadline and remaining budget are preserved to prevent bandwidth cheating.
pub fn refresh_deadline(tcb: &mut ThreadControlBlock) {
    let now = monotonic_ns();
    let deadline_ns = tcb.dl_period;
    let cur_dl = tcb.deadline_abs.load(Ordering::Acquire);
    if cur_dl == 0 || now >= cur_dl {
        tcb.deadline_abs
            .store(now.saturating_add(deadline_ns), Ordering::Release);
        tcb.dl_remaining.store(tcb.dl_runtime, Ordering::Release);
    }
}

/// Checks if thread missed its deadline.
/// Increments `DEADLINE_MISSES` and returns `true` if so.
pub fn check_deadline_miss(tcb: &ThreadControlBlock) -> bool {
    let now = monotonic_ns();
    let deadline_abs = tcb.deadline_abs.load(Ordering::Relaxed);
    if now > deadline_abs && deadline_abs != 0 {
        DEADLINE_MISSES.fetch_add(1, Ordering::Relaxed);
        return true;
    }
    false
}

/// Returns remaining execution budget (in ns) for the current period.
pub fn remaining_budget(tcb: &ThreadControlBlock) -> u64 {
    tcb.dl_remaining.load(Ordering::Acquire)
}

/// Accounts `delta_ns` of execution against a `SCHED_DEADLINE` thread's budget.
pub fn consume_budget(tcb: &ThreadControlBlock, delta_ns: u64) {
    if tcb.policy != SchedPolicy::Deadline || tcb.dl_runtime == 0 {
        return;
    }
    let _ = tcb
        .dl_remaining
        .fetch_update(Ordering::AcqRel, Ordering::Acquire, |rem| {
            Some(rem.saturating_sub(delta_ns))
        });
}

/// Called during timer tick for a DEADLINE thread.
/// Returns `true` if its runtime budget for the current slice is exhausted.
pub fn deadline_tick(tcb: &ThreadControlBlock, elapsed_ns: u64) -> bool {
    if tcb.policy != SchedPolicy::Deadline {
        return false;
    }
    if tcb.dl_runtime == 0 {
        let now = monotonic_ns();
        let deadline_abs = tcb.deadline_abs.load(Ordering::Acquire);
        return deadline_abs != 0 && now >= deadline_abs;
    }
    elapsed_ns >= remaining_budget(tcb)
}
