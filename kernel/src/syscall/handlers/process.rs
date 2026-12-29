//! # syscall/handlers/process.rs — Process thin wrappers (fork, exec, exit, wait)
//!
//! RULE SYS-03: THIN WRAPPERS ONLY — zero business logic.
//! RULE FORK-02: CoW kernel-side with page_table_lock + TLB shootdown.
//! RULE EXEC-01: copy_from_user for path, argv, envp BEFORE any processing.
//! RULE BUG-04: do_exec() must initialize %fs (TLS) before jump_to_entry.
//! RULE BUG-09: block_all_except_kill() during exec to avoid inter-exec signal.

use crate::syscall::errno::{ECHILD, EFAULT, EINTR, EINVAL};
use crate::syscall::validation::{
    copy_to_user, write_user_typed, USER_ADDR_MAX,
};

// ─────────────────────────────────────────────────────────────────────────────
// wait4() / waitid()
// ─────────────────────────────────────────────────────────────────────────────

/// `wait4(pid, status, options, rusage)` -> collected PID or errno.
pub fn sys_wait4(pid: u64, status_ptr: u64, options: u64, _rusage: u64, _a5: u64, _a6: u64) -> i64 {
    use crate::process::core::pid::Pid;
    use crate::process::lifecycle::wait::{collect, do_waitpid, WaitError, WaitOptions, WaitReason};
    use crate::scheduler::core::task::ThreadControlBlock;

    if status_ptr != 0 && status_ptr >= USER_ADDR_MAX {
        return EFAULT;
    }

    // Read TCB of current thread from gs:[0x20].
    // SAFETY: kernel GS active in syscall context.
    let tcb_ptr: u64 = unsafe { crate::arch::x86_64::smp::percpu::read_current_tcb() };
    if tcb_ptr == 0 {
        return EFAULT;
    }

    // SAFETY: tcb_ptr from gs:[0x20] is always valid during a syscall.
    let tcb = unsafe { &*(tcb_ptr as *const ThreadControlBlock) };
    let caller_pid = Pid(tcb.pid.0);
    let wait_pid = pid as i32;
    const KNOWN: u32 = WaitOptions::WNOHANG | WaitOptions::WUNTRACED | WaitOptions::WCONTINUED;
    // `__WNOTHREAD`, `__WALL` and `__WCLONE` say nothing here.
    if options as u32 & !(KNOWN | 0xE000_0000) != 0 {
        return EINVAL;
    }
    let opts = WaitOptions(options as u32 & KNOWN | WaitOptions::WEXITED | WaitOptions::COLLECTS_LATER);

    match do_waitpid(caller_pid, wait_pid, opts, tcb) {
        Ok(result) => {
            // Write wstatus into userspace if status_ptr is non-null.
            if status_ptr != 0 {
                if write_user_typed(status_ptr, result.wstatus).is_err() {
                    return EFAULT;
                }
            }
            if matches!(result.reason, WaitReason::Exited | WaitReason::Signaled) {
                // The last thing that it does: until then, the child can be asked for again.
                crate::syscall::progress::gives(result.pid.0.into());
                collect(result.pid, caller_pid);
            }
            result.pid.0 as i64
        }
        // WNOHANG set, children exist but none is zombie: return 0 (POSIX).
        Err(WaitError::WouldBlock) => 0,
        Err(WaitError::NoChild) => ECHILD,
        Err(WaitError::Interrupted) => EINTR,
    }
}

/// `waitid(idtype, id, infop, options, rusage)`.
pub fn sys_waitid(idtype: u64, id: u64, infop: u64, options: u64, _rusage: u64, _a6: u64) -> i64 {
    use crate::process::core::pid::Pid;
    use crate::process::lifecycle::wait::{do_waitpid, WaitError, WaitOptions, WaitReason};
    use crate::scheduler::core::task::ThreadControlBlock;

    if infop != 0 && infop >= USER_ADDR_MAX {
        return EFAULT;
    }

    // Read TCB of current thread from gs:[0x20].
    // SAFETY: kernel GS active in syscall context.
    let tcb_ptr: u64 = unsafe { crate::arch::x86_64::smp::percpu::read_current_tcb() };
    if tcb_ptr == 0 {
        return EFAULT;
    }

    // SAFETY: tcb_ptr from gs:[0x20] is always valid during a syscall.
    let tcb = unsafe { &*(tcb_ptr as *const ThreadControlBlock) };
    let caller_pid = Pid(tcb.pid.0);

    // idtype: P_ALL=0, P_PID=1, P_PGID=2
    // The program chooses the number: one that no process can have is not a wish for all of them.
    let wait_pid: i32 = match (idtype, i32::try_from(id)) {
        (0, _) => -1,
        (1, Ok(id @ 1..)) => id,
        (2, Ok(id)) if id != 1 => -id,
        _ => return EINVAL,
    };

    const KNOWN: u32 = WaitOptions::WNOHANG | WAIT_FOR | WaitOptions::WNOWAIT;
    const WAIT_FOR: u32 = WaitOptions::WEXITED | WaitOptions::WUNTRACED | WaitOptions::WCONTINUED;
    if options > u64::from(u32::MAX) || options as u32 & !(KNOWN | 0xE000_0000) != 0 || options as u32 & WAIT_FOR == 0 {
        return EINVAL;
    }
    let wo = WaitOptions(options as u32 & KNOWN);

    match do_waitpid(caller_pid, wait_pid, wo, tcb) {
        Ok(result) => {
            if infop != 0 {
                // siginfo_t of x86_64: si_signo, si_errno, si_code, then the union, aligned on 8 bytes: si_pid (16),
                // si_uid (20), si_status (24).
                const SIGCHLD: i32 = 17;
                const CLD_EXITED: i32 = 1;
                const CLD_KILLED: i32 = 2;
                const CLD_STOPPED: i32 = 5;
                const CLD_CONTINUED: i32 = 6;

                let (si_code, si_status) = match result.reason {
                    WaitReason::Exited => (CLD_EXITED, (result.wstatus >> 8) as i32),
                    WaitReason::Stopped => (CLD_STOPPED, (result.wstatus >> 8) as i32),
                    WaitReason::Continued => (CLD_CONTINUED, crate::process::signal::default::Signal::SIGCONT.number().into()),
                    _ => (CLD_KILLED, (result.wstatus & 0x7F) as i32),
                };

                let mut siginfo = [0u8; 128];
                siginfo[0..4].copy_from_slice(&SIGCHLD.to_ne_bytes());
                siginfo[4..8].copy_from_slice(&0i32.to_ne_bytes());
                siginfo[8..12].copy_from_slice(&si_code.to_ne_bytes());
                siginfo[16..20].copy_from_slice(&(result.pid.0 as i32).to_ne_bytes());
                siginfo[24..28].copy_from_slice(&si_status.to_ne_bytes());
                if copy_to_user(infop as *mut u8, siginfo.as_ptr(), siginfo.len()).is_err() {
                    return EFAULT;
                }
            }
            0 // waitid returns 0 on success (unlike wait4)
        }
        // WNOHANG, children present but none is zombie: success with si_pid=0 (POSIX waitid compliant).
        Err(WaitError::WouldBlock) => {
            if infop != 0 {
                let siginfo = [0u8; 128];
                if copy_to_user(infop as *mut u8, siginfo.as_ptr(), siginfo.len()).is_err() {
                    return EFAULT;
                }
            }
            0
        }
        Err(WaitError::NoChild) => ECHILD,
        Err(WaitError::Interrupted) => EINTR,
    }
}
