// kernel/src/scheduler/policies/idle.rs
//
// ═══════════════════════════════════════════════════════════════════════════════
// SCHED_IDLE policy — Background task and HLT loop
// ═══════════════════════════════════════════════════════════════════════════════
//
// The idle task is the permanent last-resort task on each CPU.
// It runs only when the run queue is empty.
//
// Behavior:
//  1. Checks if a thread is waiting in the run queue.
//  2. If yes → yields immediately (reschedule).
//  3. Otherwise → executes `hlt` to save power.
//
// The idle loop is also the delegation point to energy::c_states
// to select the optimal C-state according to expected idle time.
// ═══════════════════════════════════════════════════════════════════════════════

use crate::scheduler::core::task::{ThreadControlBlock, SCHED_IDLE_BIT};
use core::sync::atomic::Ordering;

// ─────────────────────────────────────────────────────────────────────────────
// Idle task marking
// ─────────────────────────────────────────────────────────────────────────────

/// Marks a TCB as being the idle task for its CPU.
pub fn mark_idle_thread(tcb: &mut ThreadControlBlock) {
    tcb.sched_state.fetch_or(SCHED_IDLE_BIT, Ordering::Relaxed);
}
