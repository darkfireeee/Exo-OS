//! # syscall/handlers/signal.rs — Signal thin wrappers (sigaction, kill, sigreturn)
//!
//! RULE SYS-03: THIN WRAPPERS ONLY.
//! RULE SIG-01: FORBIDDEN AtomicPtr<sigaction> in SignalTcb — trivial TOCTOU.
//! RULE SIG-02: SigactionEntry stores values DIRECTLY (handler_vaddr).
//! RULE SIG-07: SIGKILL(9) and SIGSTOP(19) non-maskable — rejected in sigmask.
//! RULE SIG-13: magic 0x5349474E verified at sigreturn BEFORE any restore.
//! RULE SIG-14: FORBIDDEN sigreturn without verifying magic — injection of fake context.
//! RULE SIG-18: FORBIDDEN writing signal frame without copy_to_user().

use crate::process::core::pcb::ProcessControlBlock;
use crate::process::core::pid::Pid;
use crate::process::core::registry::PROCESS_REGISTRY;
use crate::process::signal::default::{default_action, SigAction, SigActionKind};
use crate::process::signal::queue::SigInfo;
use crate::scheduler::core::task::ThreadControlBlock;
use crate::syscall::errno::{EAGAIN, EFAULT, EINVAL, ENOSYS, EPERM, ESRCH};
use crate::syscall::validation::{
    read_user_typed, validate_signal, write_user_typed, USER_ADDR_MAX,
};

/// Linux layout of struct sigaction (x86_64) as passed by userspace.
/// Size: 32 bytes — MUST match Linux glibc/musl ABI.
#[derive(Copy, Clone)]
#[repr(C)]
struct LinuxSigaction {
    sa_handler: u64,  // offset  0: SIG_DFL=0, SIG_IGN=1, or handler address
    sa_flags: u64,    // offset  8: SA_RESTART | SA_SIGINFO | SA_ONSTACK...
    sa_restorer: u64, // offset 16: rt_sigreturn stub address
    sa_mask: u64,     // offset 24: mask of signals blocked during handler
}

/// Returns TCB pointer of current thread from gs:[0x20].
/// Returns 0 if no thread is active (boot/idle).
///
/// # Safety
/// Kernel GS must be active (SWAPGS executed in syscall stub).
#[inline]
unsafe fn current_tcb_ptr() -> *const ThreadControlBlock {
    crate::arch::x86_64::smp::percpu::read_current_tcb() as *const ThreadControlBlock
}

// ─────────────────────────────────────────────────────────────────────────────
// POSIX signal constants
// ─────────────────────────────────────────────────────────────────────────────

pub const SIGKILL: u32 = 9;
pub const SIGSTOP: u32 = 19;

// ─────────────────────────────────────────────────────────────────────────────
// Handlers
// ─────────────────────────────────────────────────────────────────────────────

/// `rt_sigaction(signum, act_ptr, oldact_ptr, sigsetsize)` -> 0 or errno.
///
/// SIG-01: act_ptr is copied via validated userspace read — never dereferenced directly.
/// SIG-02: handler_vaddr stored by value in SigAction, not AtomicPtr.
pub fn sys_rt_sigaction(
    signum: u64,
    act_ptr: u64,
    oldact_ptr: u64,
    sigsetsize: u64,
    _a5: u64,
    _a6: u64,
) -> i64 {
    let sig = match validate_signal(signum) {
        Ok(s) => s,
        Err(e) => return e.to_errno(),
    };
    // SIGKILL and SIGSTOP — immutable (SIG-07)
    if sig == SIGKILL || sig == SIGSTOP {
        return EINVAL;
    }
    if sigsetsize != 8 {
        return EINVAL;
    }
    // Validate pointers (SYS-01)
    if act_ptr != 0 && act_ptr >= USER_ADDR_MAX {
        return EFAULT;
    }
    if oldact_ptr != 0 && oldact_ptr >= USER_ADDR_MAX {
        return EFAULT;
    }

    // Obtain current process PCB via TCB.
    // SAFETY: kernel GS active, gs:[0x20] = valid TCB pointer or 0.
    let tcb_ptr = unsafe { current_tcb_ptr() };
    if tcb_ptr.is_null() {
        return ENOSYS;
    }
    let pid = unsafe { Pid((*tcb_ptr).pid.0) };
    let pcb = match PROCESS_REGISTRY.find_by_pid(pid) {
        Some(p) => p,
        None => return EFAULT,
    };

    let sig_tcb_opt = {
        let vaddr = pcb.signal_tcb_vaddr.load(core::sync::atomic::Ordering::Acquire);
        if (0x1000..USER_ADDR_MAX).contains(&vaddr) {
            crate::syscall::validation::resolve_user_page_kernel_alias(vaddr, act_ptr != 0)
                .ok()
                .map(|alias| unsafe { &*(alias as *const crate::process::signal::tcb::SignalTcb) })
        } else {
            None
        }
    };

    // Read old action and write it to oldact_ptr if requested.
    if oldact_ptr != 0 {
        let mut old_action = {
            let handlers = pcb.sig_handlers.lock();
            handlers.get(sig as u8)
        };
        if let Some(stcb) = sig_tcb_opt {
            if let Some(entry) = stcb.atomic_get_action(sig as u8) {
                old_action = SigAction {
                    kind: if entry.is_dfl() {
                        default_action(sig as u8).kind
                    } else if entry.is_ign() {
                        SigActionKind::Ignore
                    } else {
                        SigActionKind::User
                    },
                    handler: entry.handler_vaddr,
                    flags: entry.flags,
                    mask: entry.mask,
                    restorer: entry.restorer,
                };
            }
        }
        // Construct LinuxSigaction from SigAction (for userspace ABI).
        let linux_old = LinuxSigaction {
            // 0: the default, which may be to ignore it. 1: ignored because the program wants it.
            sa_handler: old_action.handler,
            sa_flags: old_action.flags as u64,
            sa_restorer: old_action.restorer,
            sa_mask: old_action.mask,
        };
        if write_user_typed(oldact_ptr, linux_old).is_err() {
            return EFAULT;
        }
    }

    // Read and install new action if act_ptr is provided.
    if act_ptr != 0 {
        let linux_act = match read_user_typed::<LinuxSigaction>(act_ptr) {
            Ok(act) => act,
            Err(_) => return EFAULT,
        };

        let kind = match linux_act.sa_handler {
            0 => default_action(sig as u8).kind,
            1 => SigActionKind::Ignore,
            _ => SigActionKind::User,
        };

        let new_action = SigAction {
            kind,
            handler: linux_act.sa_handler,
            flags: linux_act.sa_flags as u32,
            mask: linux_act.sa_mask,
            restorer: linux_act.sa_restorer,
        };

        {
            let mut handlers = pcb.sig_handlers.lock();
            handlers.set(sig as u8, new_action);
        }
        if kind == SigActionKind::Ignore {
            // POSIX: one that waits already is forgotten, blocked or not.
            pcb.for_each_thread_ptr(|thread| {
                // SAFETY: a thread of the list of the process that calls.
                unsafe { &*thread }.sig_queue.forget(1 << (sig - 1));
            });
        }
        if let Some(stcb) = sig_tcb_opt {
            let entry = crate::process::signal::tcb::SigactionEntry {
                handler_vaddr: linux_act.sa_handler,
                flags: linux_act.sa_flags as u32,
                _pad: 0,
                mask: linux_act.sa_mask,
                restorer: linux_act.sa_restorer,
            };
            let _ = stcb.atomic_set_action(sig as u8, entry);
        }
    }

    0 // success
}

/// `rt_sigprocmask(how, set_ptr, oldset_ptr, sigsetsize)` -> 0 or errno.
pub fn sys_rt_sigprocmask(
    how: u64,
    set_ptr: u64,
    oldset_ptr: u64,
    sigsetsize: u64,
    _a5: u64,
    _a6: u64,
) -> i64 {
    // how: SIG_BLOCK=0, SIG_UNBLOCK=1, SIG_SETMASK=2
    if how > 2 {
        return EINVAL;
    }
    if sigsetsize != 8 {
        return EINVAL;
    }
    if set_ptr != 0 && set_ptr >= USER_ADDR_MAX {
        return EFAULT;
    }
    if oldset_ptr != 0 && oldset_ptr >= USER_ADDR_MAX {
        return EFAULT;
    }

    // Obtain TCB of current thread.
    // SAFETY: kernel GS active in syscall context.
    let tcb_ptr = unsafe { current_tcb_ptr() };
    if tcb_ptr.is_null() {
        return ENOSYS;
    }
    let tcb = unsafe { &*tcb_ptr };

    // Read old mask.
    let old_mask = tcb.signal_mask.load(core::sync::atomic::Ordering::Acquire);

    // Write oldset if requested.
    if oldset_ptr != 0 {
        if write_user_typed(oldset_ptr, old_mask).is_err() {
            return EFAULT;
        }
    }

    // Apply new mask if set_ptr is provided.
    if set_ptr != 0 {
        let new_set = match read_user_typed::<u64>(set_ptr) {
            Ok(set) => set,
            Err(_) => return EFAULT,
        };

        let computed = match how {
            0 => old_mask | new_set,  // SIG_BLOCK
            1 => old_mask & !new_set, // SIG_UNBLOCK
            2 => new_set,             // SIG_SETMASK
            _ => return EINVAL,
        };
        // Force SIGKILL/SIGSTOP unblockable and remove invalid bit 64.
        let safe_mask = crate::process::signal::mask::SigMask::from(computed).0;
        tcb.signal_mask
            .store(safe_mask, core::sync::atomic::Ordering::Release);
        // Again, it would say that the mask was this one before.
        crate::syscall::progress::done();

        if let Some(pcb) = PROCESS_REGISTRY.find_by_pid(Pid(tcb.pid.0)) {
            let tid = crate::process::core::pid::Tid(tcb.tid as u32);
            let mut thread_ptr = pcb.find_thread_by_tid(tid);
            if thread_ptr.is_null() {
                thread_ptr = pcb.find_alive_thread();
            }
            if !thread_ptr.is_null() {
                let thread = unsafe { &*thread_ptr };
                crate::process::signal::delivery::sync_pending_after_unblock(thread, safe_mask);
            }
            if pcb.thread_count.load(core::sync::atomic::Ordering::Acquire) <= 1 {
                let vaddr = pcb
                    .signal_tcb_vaddr
                    .load(core::sync::atomic::Ordering::Acquire);
                if (0x1000..USER_ADDR_MAX).contains(&vaddr) {
                    if let Ok(alias) =
                        crate::syscall::validation::resolve_user_page_kernel_alias(vaddr, true)
                    {
                        let stcb =
                            unsafe { &*(alias as *const crate::process::signal::tcb::SignalTcb) };
                        stcb.set_mask(safe_mask);
                    }
                }
            }
        }
    }

    0 // success
}

/// FIX-07 / VAR-08: Enforces Zero-Trust / Pledge confinement on cross-PID signals.
/// Processes pledged without `PROC` (`NO_FORK | NO_PROCESS_CREATE`) or quarantined
/// (`SANDBOX_FULL`) cannot signal other PIDs, and `NO_RING1_CRITICAL_IPC` processes
/// cannot signal init (PID 1) or registered Ring 1 services. A program that did not come with the system only acts on
/// those of its own command. The same for a priority or a processor: see `sched.rs`.
pub(super) fn may_act_on(caller_pid: u32, target_pid: u32) -> bool {
    use crate::security::zero_trust::restriction_flags;
    let restrictions = crate::security::zero_trust::process_restrictions(caller_pid);
    if (restrictions
        & (restriction_flags::NO_FORK
            | restriction_flags::NO_PROCESS_CREATE
            | restriction_flags::SANDBOX_FULL))
        != 0
    {
        return false;
    }
    if (restrictions & restriction_flags::NO_RING1_CRITICAL_IPC) != 0
        && (target_pid == 1
            || crate::security::service_class_of(Pid(target_pid))
                != crate::security::ServiceClass::Unknown)
    {
        return false;
    }
    // A program that did not come with the system leaves the others alone, even those of the same person.
    !crate::security::capability::files::is_a_stranger(caller_pid) || crate::security::activity::are_together(caller_pid, target_pid)
}

/// Whether `caller` may send this signal to `target`: itself, those of the same user, and what the work of some
/// servers needs. `root` may stop everybody but the kernel says no to a confined program: see the function above.
fn may_signal(caller: &ProcessControlBlock, target: &ProcessControlBlock, signal: u64) -> bool {
    use crate::process::signal::Signal;
    use crate::security::{service_class_of, ServiceClass};
    if caller.pid == target.pid {
        return true;
    }
    if !may_act_on(caller.pid.0, target.pid.0) {
        return false;
    }
    let (from, to) = (caller.get_creds(), target.get_creds());
    // The real and saved ones of the target: those that it cannot take from somebody else.
    if caller.is_root() || [from.uid, from.euid].iter().any(|uid| [to.uid, to.suid].contains(uid)) {
        return true;
    }
    let is_service = service_class_of(target.pid) != ServiceClass::Unknown || target.pid.0 <= 1;
    match service_class_of(caller.pid) {
        // What the user types: Ctrl-C and the like.
        ServiceClass::TtyServer => {
            let typed = [Signal::SIGINT, Signal::SIGQUIT, Signal::SIGTSTP, Signal::SIGHUP, Signal::SIGWINCH, Signal::SIGCONT];
            typed.iter().any(|sent| u64::from(sent.number()) == signal)
        }
        ServiceClass::ExoShield => !is_service,
        ServiceClass::DeviceServer => service_class_of(target.pid) == ServiceClass::VirtioDriver,
        _ => false,
    }
}

/// A signal of this program.
fn from(caller: &ProcessControlBlock, signal: u64, by: i32) -> SigInfo {
    SigInfo::from_program(signal as u8, by, caller.pid.0, caller.get_creds().uid)
}

/// `kill` for a group of processes, or for all of them: those that the caller may signal. `init` is left alone.
fn signal_group(caller: &ProcessControlBlock, group: Option<u32>, signal: u64) -> i64 {
    use crate::process::signal::delivery::send_to_process;
    let (mut seen, mut sent) = (false, false);
    PROCESS_REGISTRY.for_each(|target| {
        let is_meant = match group {
            Some(group) => target.pgroup_id() == group,
            None => target.pid != caller.pid,
        };
        if !is_meant || target.pid.0 <= 1 || target.is_exiting() {
            return;
        }
        seen = true;
        if may_signal(caller, target, signal) {
            sent |= signal == 0 || send_to_process(target.pid, from(caller, signal, SigInfo::SI_USER)).is_ok();
        }
    });
    match (seen, sent) {
        (_, true) => 0,
        (true, false) => EPERM,
        (false, false) => ESRCH,
    }
}

/// `kill(pid, sig)` -> 0 or errno.
pub fn sys_kill(pid: u64, signum: u64, _a3: u64, _a4: u64, _a5: u64, _a6: u64) -> i64 {
    use crate::process::signal::delivery::{send_to_process, SendError};

    let caller_pid = crate::syscall::fast_path::syscall_current_pid();
    let Some(caller) = PROCESS_REGISTRY.find_by_pid(Pid(caller_pid)) else { return EPERM };
    if signum != 0 {
        if let Err(error) = validate_signal(signum) {
            return error.to_errno();
        }
    }
    let real_pid = match i32::try_from(pid as i64) {
        Ok(0) => return signal_group(caller, Some(caller.pgroup_id()), signum),
        Ok(-1) => return signal_group(caller, None, signum),
        Ok(group @ ..0) => return signal_group(caller, Some(group.unsigned_abs()), signum),
        Ok(pid) => pid as u32,
        Err(_) => return ESRCH,
    };
    let Some(target) = PROCESS_REGISTRY.find_by_pid(Pid(real_pid)) else { return ESRCH };
    if !may_signal(caller, target, signum) {
        return EPERM;
    }
    if signum == 0 {
        return 0;
    }

    match send_to_process(target.pid, from(caller, signum, SigInfo::SI_USER)) {
        Ok(()) => {
            crate::syscall::progress::done();
            0
        }
        Err(SendError::Full) => EAGAIN,
        Err(_) => ESRCH,
    }
}

/// `tgkill(tgid, tid, sig)` -> 0 or errno.
///
/// Sends a signal to a specific thread (tid) in the group (tgid).
pub fn sys_tgkill(tgid: u64, tid: u64, signum: u64, _a4: u64, _a5: u64, _a6: u64) -> i64 {
    use crate::process::signal::delivery::send_to_thread;

    if tgid == 0 || tgid >= 4_194_304 {
        return ESRCH;
    }
    if tid == 0 || tid >= 4_194_304 {
        return ESRCH;
    }

    // Read caller PID to fill SigInfo.
    // SAFETY: kernel GS active in syscall context.
    let sender_pid: u32 = unsafe {
        let ptr = crate::arch::x86_64::smp::percpu::read_current_tcb();
        if ptr == 0 {
            return EFAULT;
        }
        (*(ptr as *const ThreadControlBlock)).pid.0
    };

    let pcb = match PROCESS_REGISTRY.find_by_pid(Pid(tgid as u32)) {
        Some(p) => p,
        None => return ESRCH,
    };

    // Verify POSIX privileges & Zero-Trust confinement for tgkill (FIX-07 / VAR-08)
    let Some(caller) = PROCESS_REGISTRY.find_by_pid(Pid(sender_pid)) else { return EPERM };
    if !may_signal(caller, pcb, signum) {
        return EPERM;
    }

    // Target specific thread `tid` if it exists in the group, otherwise fallback if tid == tgid or 0.
    let mut thread_ptr = pcb.find_thread_by_tid(crate::process::core::pid::Tid(tid as u32));
    if thread_ptr.is_null() && (tid == tgid || tid == 0) {
        thread_ptr = pcb.find_alive_thread();
    }
    if thread_ptr.is_null() {
        return ESRCH;
    }

    if signum == 0 {
        return 0;
    }

    let sig = match validate_signal(signum) {
        Ok(s) => s,
        Err(e) => return e.to_errno(),
    };

    // SAFETY: thread_ptr retained by PCB.
    let thread = unsafe { &*thread_ptr };
    if !send_to_thread(pcb, thread, from(caller, u64::from(sig), SigInfo::SI_TKILL)) {
        return EAGAIN;
    }
    crate::syscall::progress::done();
    0
}

/// `sigaltstack(ss, oss)` -> 0 or errno.
///
/// Reads/writes current thread sigaltstack.
/// Layout `struct stack_t` x86_64 (24 bytes):
///   [0]  ss_sp    (u64) — base address of alternate stack
///   [8]  ss_flags (i32) — SS_ONSTACK=1, SS_DISABLE=2
///   [12] _pad     (u32)
///   [16] ss_size  (u64) — size in bytes
pub fn sys_sigaltstack(ss_ptr: u64, oss_ptr: u64, _a3: u64, _a4: u64, _a5: u64, _a6: u64) -> i64 {
    use crate::process::signal::handler::{SigAltStack, SS_DISABLE};

    if ss_ptr != 0 && ss_ptr >= USER_ADDR_MAX {
        return EFAULT;
    }
    if oss_ptr != 0 && oss_ptr >= USER_ADDR_MAX {
        return EFAULT;
    }

    // Read current TCB from gs:[0x20].
    // SAFETY: kernel GS active during a syscall.
    let tcb_ptr = unsafe { current_tcb_ptr() };
    if tcb_ptr.is_null() {
        return ENOSYS;
    }

    let pid = unsafe { Pid((*tcb_ptr).pid.0) };
    let pcb = match PROCESS_REGISTRY.find_by_pid(pid) {
        Some(p) => p,
        None => return EFAULT,
    };

    let target_tid = crate::process::core::pid::Tid(unsafe { (*tcb_ptr).tid as u32 });
    let mut thread_ptr = pcb.find_thread_by_tid(target_tid);
    if thread_ptr.is_null() {
        thread_ptr = pcb.find_alive_thread();
    }
    if thread_ptr.is_null() {
        return EFAULT;
    }

    // SAFETY: thread_ptr retained by PCB; caller = current thread.
    let thread = unsafe { &mut *thread_ptr };

    // Export old sigaltstack if oss_ptr is provided.
    if oss_ptr != 0 {
        let disabled = thread.addresses.sigaltstack_top() == 0;
        let old = SigAltStack {
            ss_sp: if disabled { 0 } else { thread.addresses.sigaltstack_base },
            ss_flags: if disabled { SS_DISABLE } else { 0 },
            _pad: 0,
            ss_size: if disabled { 0 } else { thread.addresses.sigaltstack_size },
        };
        if write_user_typed(oss_ptr, old).is_err() {
            return EFAULT;
        }
    }

    // Install new sigaltstack if ss_ptr is provided.
    if ss_ptr != 0 {
        let ss = match read_user_typed::<SigAltStack>(ss_ptr) {
            Ok(ss) => ss,
            Err(_) => return EFAULT,
        };
        const MINSIGSTKSZ: u64 = 2048;

        if ss.ss_flags & SS_DISABLE != 0 {
            // SS_DISABLE: disable current sigaltstack.
            thread.addresses.sigaltstack_base = 0;
            thread.addresses.sigaltstack_size = 0;
        } else if ss.ss_flags != 0 {
            return EINVAL; // unknown flags
        } else {
            if ss.ss_size < MINSIGSTKSZ {
                return EINVAL;
            }
            thread.addresses.sigaltstack_base = ss.ss_sp;
            thread.addresses.sigaltstack_size = ss.ss_size;
        }
    }

    0
}
