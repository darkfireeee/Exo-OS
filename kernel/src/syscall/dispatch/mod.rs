//! # syscall/dispatch/mod.rs — Dispatch to syscall handlers
//!
//! Orchestrates the full pipeline of a system call:
//!
//! ```text
//! syscall_rust_handler(frame)
//!        │
//!        ├─ [0] Syscall number validation (bounds)
//!        ├─ [1] Fast-path check (getpid, gettid, clock_gettime…)
//!        │       └─ direct return if handled (~40-150 cycles)
//!        ├─ [2] Compat translation (alternate Linux numbers)
//!        ├─ [3] Handler selection in table.rs (O(1))
//!        ├─ [4] Handler execution
//!        └─ [5] Post-dispatch: signal pending check (RULE SIGNAL-01)
//! ```
//!
//! ## Security Invariants
//! - No handler is called with a number outside `[0, SYSCALL_TABLE_SIZE)`.
//! - Registers `rdi..r9` are never falsified before handler.
//! - Result is always written into `frame.rax` before return.
//!
//! ## UNSAFE CONTRACT RULE (regle_bonus.md)
//! Every `unsafe {}` block is preceded by a `// SAFETY:` comment.

mod finish;
pub mod process_ops;
pub mod signals;
pub mod stats;

pub use finish::{post_dispatch, post_dispatch_defer_resched};
pub use process_ops::{
    handle_clone_inplace, handle_execve_inplace, handle_fork_like_inplace,
};
pub use signals::handle_sigreturn_inplace;
pub use stats::dispatch_stats;

use crate::arch::x86_64::cpu::tsc::read_tsc;
use crate::arch::x86_64::smp::kernel_lock::{kernel_lock_enter, kernel_lock_leave};
use crate::arch::x86_64::syscall::SyscallFrame;
use crate::scheduler::core::switch::current_thread_raw;
use crate::security::audit::syscall_audit::{
    audit_syscall_entry, audit_syscall_exit, AuditVerdict,
};
use crate::syscall::compat::linux::translate_linux_nr;
use crate::syscall::fast_path::{try_fast_path, try_without_lock};
use crate::syscall::numbers::{is_valid_syscall, ENOSYS};
use crate::syscall::table::get_handler;
use crate::syscall::together::try_together;
use finish::{finish, finish_audited_syscall};

// ─────────────────────────────────────────────────────────────────────────────
// Main dispatch entry point
// ─────────────────────────────────────────────────────────────────────────────

/// Dispatches the system call described by `frame`.
///
/// This function is called from `arch::x86_64::syscall::syscall_rust_handler`.
///
/// ## Contract
/// - `frame` is a `SyscallFrame` validated by ASM stub `syscall_entry_asm`.
/// - GS is the kernel GS (SWAPGS performed in stub).
/// - Preemption is ACTIVE (not in an ISR).
///
/// ## The lock of the kernel
/// The numbers, the audit and the rights are checked before it is taken: these only use counters and locks of their
/// own. Several processors do this at the same time. So do the calls that only look at the program itself
/// ([`try_without_lock`]). Those of `syscall/together` share the lock. From then on, and as soon as something is refused, the lock is held; it is given back
/// before the end of the call is noted, unless a signal or another program waits.
#[no_mangle]
pub fn dispatch(frame: &mut SyscallFrame) {
    // ── [0] Start instrumentation ──────────────────────────────────────────
    let tsc_start = read_tsc();
    stats::inc_total();

    // ── [1] Argument extraction ───────────────────────────────────────────
    let nr = frame.rax;
    let arg1 = frame.rdi;
    let arg2 = frame.rsi;
    let arg3 = frame.rdx;
    let arg4 = frame.r10;
    let arg5 = frame.r8;
    let arg6 = frame.r9;

    // ── [2] Syscall number validation ─────────────────────────────────────
    if !is_valid_syscall(nr) {
        kernel_lock_enter();
        stats::inc_enosys();
        frame.rax = ENOSYS as u64;
        post_dispatch(frame, tsc_start);
        return;
    }

    // ── [2b] Audit syscall entry (FIX-APP-02 — GAP-02) ────────────────────
    // audit_syscall_entry() evaluates audit rules and can block the syscall
    // even before its execution (AuditVerdict::DenyEperm / ::Kill).
    // Only affects sensitive syscalls defined in audit/rules.rs.
    // RULE SAU-01: triggers no recursive calls.
    let (caller_pid, caller_tid, caller_uid) = {
        let tcb_ptr = current_thread_raw();
        if tcb_ptr.is_null() {
            (0u32, 0u32, 0u16)
        } else {
            // SAFETY: current_thread_raw() returns a valid pointer or null.
            // Lifetime is bounded to this stack frame (no scheduler swap possible here).
            let tcb = unsafe { &*tcb_ptr };
            let pid = tcb.pid.0;
            let uid = if pid == 0 {
                0
            } else {
                crate::process::core::registry::PROCESS_REGISTRY
                    .find_by_pid(crate::process::core::pid::Pid(pid))
                    // Never 0 for somebody who is not `root`.
                    .map(|pcb| u16::try_from(pcb.euid_fast()).unwrap_or(u16::MAX))
                    .unwrap_or(0)
            };
            (pid, tcb.tid as u32, uid)
        }
    };
    let (verdict, call) = audit_syscall_entry(nr as u32, caller_pid, caller_tid, caller_uid);
    if verdict != AuditVerdict::Allow {
        kernel_lock_enter();
    }
    match verdict {
        AuditVerdict::Allow => {}
        AuditVerdict::DenyEperm => {
            frame.rax = crate::syscall::numbers::EPERM as u64;
            post_dispatch(frame, tsc_start);
            return;
        }
        AuditVerdict::DenyEnosys => {
            frame.rax = ENOSYS as u64;
            post_dispatch(frame, tsc_start);
            return;
        }
        AuditVerdict::Kill => {
            // Thread marked for termination — immediate SIGKILL signal (RULE SAU-02).
            if caller_pid != 0 {
                let _ = crate::process::signal::delivery::send_signal_number_to_pid(
                    crate::process::core::pid::Pid(caller_pid),
                    9, // SIGKILL
                );
            }
            frame.rax = crate::syscall::numbers::EPERM as u64;
            post_dispatch(frame, tsc_start);
            return;
        }
    }

    // ── [2c] Zero-Trust verify_syscall (FIX-APP-01 — GAP-01) ───────────────
    // verify_syscall() is wired here for non-fast-path syscalls.
    if nr != crate::syscall::numbers::SYS_SCHED_YIELD
        && nr != crate::syscall::numbers::SYS_GETPID
        && nr != crate::syscall::numbers::SYS_CLOCK_GETTIME
        && !crate::security::zero_trust::verify::may_call_anything(caller_pid)
    {
        let zt_ok = {
            use crate::security::zero_trust::{awaits_a_look, context_for_caller, verify_syscall};
            if awaits_a_look(caller_pid) && !matches!(nr, crate::syscall::numbers::SYS_EXIT | crate::syscall::numbers::SYS_EXIT_GROUP) {
                kernel_lock_enter();
                crate::security::activity::wait_for_a_look(caller_pid);
                kernel_lock_leave();
            }
            let ctx = context_for_caller(caller_pid, caller_tid);
            verify_syscall(&ctx, nr).is_ok()
        };
        if !zt_ok {
            // `verify_syscall` has told `exo_shield`.
            kernel_lock_enter();
            frame.rax = crate::syscall::numbers::EPERM as u64;
            audit_syscall_exit(&call, crate::syscall::numbers::EPERM as i64);
            post_dispatch(frame, tsc_start);
            return;
        }
    }

    if let Some(result) = try_without_lock(nr, arg1, arg2) {
        stats::inc_fast_path();
        frame.rax = result as u64;
        finish(frame, nr, &call, result, tsc_start);
        return;
    }
    if let Some(result) = try_together(nr, [arg1, arg2, arg3, arg4, arg5, arg6]) {
        frame.rax = result as u64;
        finish(frame, nr, &call, result, tsc_start);
        return;
    }
    kernel_lock_enter();

    // ── [3] Fast-path  ─────────────────────────────────────────────────────
    // Covers high-frequency syscalls without allocation or lock.
    if let Some(result) = try_fast_path(nr, arg1, arg2, arg3, arg4, arg5, arg6) {
        stats::inc_fast_path();
        frame.rax = result as u64;
        finish(frame, nr, &call, result, tsc_start);
        return;
    }

    // ── [4] Linux compat number translation ────────────────────────────────
    let effective_nr = match translate_linux_nr(nr) {
        Some(translated) => {
            stats::inc_compat();
            translated
        }
        None => nr,
    };

    // ── [5] Special case rt_sigreturn — needs access to arch frame ────────
    if effective_nr == crate::syscall::numbers::SYS_RT_SIGRETURN {
        handle_sigreturn_inplace(frame);
        audit_syscall_exit(&call, frame.rax as i64);
        post_dispatch(frame, tsc_start);
        return;
    }

    // ── [5b] Special case fork/vfork — needs frame.rcx and frame.rsp ───────
    if effective_nr == crate::syscall::numbers::SYS_FORK {
        stats::syscall_trace(b"sys_fork: dispatch\n");
        let result =
            handle_fork_like_inplace(frame, crate::process::lifecycle::fork::ForkFlags::default());
        stats::syscall_trace(b"sys_fork: result\n");
        frame.rax = result as u64;
        finish_audited_syscall(effective_nr, &call, result);
        post_dispatch_defer_resched(frame, tsc_start);
        stats::syscall_trace(b"sys_fork: post\n");
        return;
    }

    if effective_nr == crate::syscall::numbers::SYS_VFORK {
        let result = handle_fork_like_inplace(
            frame,
            crate::process::lifecycle::fork::ForkFlags(
                crate::process::lifecycle::fork::ForkFlags::VFORK,
            ),
        );
        frame.rax = result as u64;
        finish_audited_syscall(effective_nr, &call, result);
        post_dispatch_defer_resched(frame, tsc_start);
        return;
    }

    if effective_nr == crate::syscall::numbers::SYS_CLONE {
        let result = handle_clone_inplace(frame);
        frame.rax = result as u64;
        finish_audited_syscall(effective_nr, &call, result);
        post_dispatch_defer_resched(frame, tsc_start);
        return;
    }

    // ── [5c] Special case execve — modifies frame to jump to new binary ────
    if effective_nr == crate::syscall::numbers::SYS_EXECVE {
        handle_execve_inplace(frame);
        finish_audited_syscall(effective_nr, &call, frame.rax as i64);
        // No post_dispatch after successful execve (new image). On
        // failure, the process continues in the old image and must deliver
        // its pending signals before returning to userspace.
        if (frame.rax as i64) < 0 {
            post_dispatch(frame, tsc_start);
        }
        return;
    }

    // ── [6] Slow-path: lookup in table ────────────────────────────────────
    stats::inc_slow_path();
    let handler = get_handler(effective_nr);

    // ── [7] Handler execution ─────────────────────────────────────────────
    let mut result = handler(arg1, arg2, arg3, arg4, arg5, arg6);
    // It wants a file that it was not given: a person says yes or no, and the call starts again.
    while result == crate::security::capability::questions::ASKED {
        result = if crate::security::capability::questions::wait_for_the_answer(caller_pid) {
            handler(arg1, arg2, arg3, arg4, arg5, arg6)
        } else {
            crate::syscall::numbers::EACCES
        };
    }

    // ── [7b] Accounting for an ENOSYS error ───────────────────────────────
    if result == ENOSYS {
        stats::inc_enosys();
    }

    // ── [8] Writing result ────────────────────────────────────────────────
    frame.rax = result as u64;

    // ── [8b] + [9] Audit, signals, preemption, instrumentation ────────────
    finish(frame, effective_nr, &call, result, tsc_start);
}

// ─────────────────────────────────────────────────────────────────────────────
// Test / diagnostic wrappers
// ─────────────────────────────────────────────────────────────────────────────

/// Directly invokes syscall number `nr` with given arguments,
/// without going through the ASM frame. Used by internal tests.
#[cfg(any(test, feature = "syscall_test"))]
pub fn invoke_direct(
    nr: u64,
    arg1: u64,
    arg2: u64,
    arg3: u64,
    arg4: u64,
    arg5: u64,
    arg6: u64,
) -> i64 {
    if !is_valid_syscall(nr) {
        return ENOSYS;
    }
    if let Some(r) = try_fast_path(nr, arg1, arg2, arg3, arg4, arg5, arg6) {
        return r;
    }
    let effective_nr = translate_linux_nr(nr).unwrap_or(nr);
    let handler = get_handler(effective_nr);
    handler(arg1, arg2, arg3, arg4, arg5, arg6)
}
