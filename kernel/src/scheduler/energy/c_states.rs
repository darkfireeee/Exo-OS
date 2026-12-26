// kernel/src/scheduler/energy/c_states.rs
//
// ═══════════════════════════════════════════════════════════════════════════════
// C-States — CPU sleep state management
// ═══════════════════════════════════════════════════════════════════════════════
//
// RULE CSTATE-01: fetch_min for RT constraint.
//   When an RT thread is active, the allowed C-state cannot exceed C1.
//   The update uses `fetch_min` to ensure that the most restrictive C-state
//   is always respected.
//
// Supported C-states:
//   C0 = active (no action)
//   C1 = HLT (a few microseconds wakeup latency)
//   C2 = MWAIT + hint (tens of µs)
//   C3 = deep sleep (hundreds of µs — forbidden in the presence of RT threads)
// ═══════════════════════════════════════════════════════════════════════════════

use crate::scheduler::smp::topology::MAX_CPUS;
use core::sync::atomic::{AtomicU8, Ordering};

// ─────────────────────────────────────────────────────────────────────────────
// C-state levels
// ─────────────────────────────────────────────────────────────────────────────

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum CState {
    C0 = 0, // Active
    C1 = 1, // HLT
    C2 = 2, // MWAIT/light
    C3 = 3, // Deep sleep
}

// ─────────────────────────────────────────────────────────────────────────────
// Per-CPU C-state constraint (fetch_min — RULE CSTATE-01)
// ─────────────────────────────────────────────────────────────────────────────

/// Maximum C-state constraint per CPU (0 = no constraint = C3 allowed).
/// An RT thread enforces C1 using `fetch_min(C1 as u8)`.
static CSTATE_MAX: [AtomicU8; MAX_CPUS] =
    [const { AtomicU8::new(CState::C3 as u8) }; MAX_CPUS];

/// BUG-FIX G: count of active RT threads per CPU.
/// Before this fix, `release_rt_constraint()` restored C3 immediately
/// even if other RT threads were still running on the same CPU.
static RT_ACTIVE_COUNT: [AtomicU8; MAX_CPUS] =
    [const { AtomicU8::new(0) }; MAX_CPUS];

// ─────────────────────────────────────────────────────────────────────────────
// C-state entry
// ─────────────────────────────────────────────────────────────────────────────

/// Initializes C-states subsystem for `nr_cpus` CPUs.
///
/// # Safety
/// Called once from scheduler::init().
pub unsafe fn init(nr_cpus: usize) {
    for cpu in 0..nr_cpus.min(MAX_CPUS) {
        CSTATE_MAX[cpu].store(CState::C3 as u8, Ordering::Relaxed);
        RT_ACTIVE_COUNT[cpu].store(0, Ordering::Relaxed);
    }
}
