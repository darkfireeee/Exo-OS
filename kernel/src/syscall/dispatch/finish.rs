//! # syscall/dispatch/finish.rs — The end of a system call: audit, signals, preemption, instrumentation

use super::signals::check_and_deliver_signals;
use super::stats;
use crate::arch::x86_64::smp::kernel_lock::{kernel_lock_enter, kernel_lock_leave};
use crate::arch::x86_64::syscall::SyscallFrame;
use crate::scheduler::core::switch::current_thread_raw;
use crate::security::audit::syscall_audit::{audit_syscall_exit, AuditedCall};

/// Pairs `audit_syscall_exit` with the audit of the life of processes.
#[inline]
pub(super) fn finish_audited_syscall(effective_nr: u64, call: &AuditedCall, result: i64) {
    audit_syscall_exit(call, result);
    let is_critical_syscall = effective_nr == crate::syscall::numbers::SYS_EXECVE
        || effective_nr == crate::syscall::numbers::SYS_CLONE
        || effective_nr == crate::syscall::numbers::SYS_FORK
        || effective_nr == crate::syscall::numbers::SYS_VFORK;
    if is_critical_syscall {
        use crate::security::audit::logger::{log_event, AuditCategory, AuditOutcome};
        let outcome = if result < 0 {
            AuditOutcome::Error
        } else {
            AuditOutcome::Allow
        };
        log_event(
            AuditCategory::Process,
            call.pid,
            call.tid,
            call.uid,
            effective_nr as u32,
            result as i32,
            outcome,
            [0u8; 8],
        );
    }
}

/// The end of a call that goes back to the program that made it. Usually nothing waits: the lock is given back first,
/// for the other processors.
pub(super) fn finish(frame: &mut SyscallFrame, effective_nr: u64, call: &AuditedCall, result: i64, tsc_start: u64) {
    // SAFETY: the current thread is alive.
    let is_expected = unsafe { current_thread_raw().as_ref() }.is_none_or(|tcb| tcb.has_signal_pending() || tcb.need_resched());
    if is_expected {
        kernel_lock_enter();
        finish_audited_syscall(effective_nr, call, result);
        post_dispatch_inner(frame, tsc_start, true, Some(effective_nr));
    } else {
        // Interrupts are off until the program goes on: what comes now interrupts it as soon as it does.
        kernel_lock_leave();
        finish_audited_syscall(effective_nr, call, result);
        if result < 0 {
            crate::arch::x86_64::syscall::record_syscall_error();
        }
        stats::sample_latency(tsc_start);
    }
}

/// Actions performed after each dispatch.
#[inline]
pub fn post_dispatch(frame: &mut SyscallFrame, tsc_start: u64) {
    post_dispatch_inner(frame, tsc_start, true, None);
}

#[inline]
pub fn post_dispatch_defer_resched(frame: &mut SyscallFrame, tsc_start: u64) {
    post_dispatch_inner(frame, tsc_start, false, None);
}

#[inline]
fn post_dispatch_inner(frame: &mut SyscallFrame, tsc_start: u64, allow_resched: bool, call: Option<u64>) {
    if (frame.rax as i64) < 0 {
        crate::arch::x86_64::syscall::record_syscall_error();
    }

    // ── Pending signal delivery (RULE SIGNAL-01) ─────────────────────────
    check_and_deliver_signals(frame, call);

    // ── Preemption requested upon syscall return ──────────────────────────
    if allow_resched {
        unsafe {
            let _ = crate::scheduler::core::switch::schedule_current_if_needed();
        }
    }

    // ── Latency instrumentation (1/256 sample) ───────────────────────────
    stats::sample_latency(tsc_start);
}
