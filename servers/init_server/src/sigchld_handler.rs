use core::sync::atomic::{AtomicBool, Ordering};

use super::syscall;

static SIGCHLD_RECEIVED: AtomicBool = AtomicBool::new(false);
static SHUTDOWN_REQUESTED: AtomicBool = AtomicBool::new(false);

// Kernel ABI layout (rt_sigaction): handler@0, flags@8, restorer@16, mask@24.
// The `restorer` field is MANDATORY: without it, the kernel reads restorer=0 and the
// handler's `ret` jumps to 0 (SEGV). See exo_syscall_abi::sigreturn_trampoline.
#[repr(C)]
struct Sigaction {
    handler: u64,
    flags: u64,
    restorer: u64,
    mask: u64,
}

extern "C" fn sigchld_handler(_sig: i32) {
    SIGCHLD_RECEIVED.store(true, Ordering::Release);
}

extern "C" fn sigterm_handler(_sig: i32) {
    SHUTDOWN_REQUESTED.store(true, Ordering::Release);
}

pub unsafe fn install_handlers() {
    let chld_sa = Sigaction {
        handler: sigchld_handler as *const () as u64,
        flags: syscall::SA_RESTART | syscall::SA_RESTORER,
        restorer: syscall::sigreturn_trampoline(),
        mask: 0,
    };
    let term_sa = Sigaction {
        handler: sigterm_handler as *const () as u64,
        flags: syscall::SA_RESTART | syscall::SA_RESTORER,
        restorer: syscall::sigreturn_trampoline(),
        mask: 0,
    };

    // FIX-SIGACTION-25: race #25 was partially addressed by the previous fixes
    // (vfork -> fork + CoW restricted to genuinely writable pages + freeing the
    // last CoW reference). We now restore sigsetsize = 8 (4th argument of
    // rt_sigaction) so that SIGCHLD is actually delivered to the userspace
    // handler and init_server can reap its children via wait4(WNOHANG).
    //
    // Without this fix, sys_rt_sigaction() returns EINVAL because sigsetsize == 0,
    // the handlers are NOT installed, and SIGCHLD falls back to the default action
    // (Ignore). init_server can then no longer reap zombies, and the service table
    // becomes desynchronized: this is a prerequisite for supervision to work and
    // for the `exosh` shell to be reached.
    //
    // The kernel strictly requires sigsetsize == 8 (see syscall/handlers/signal.rs
    // line 77: `if sigsetsize != 8 { return EINVAL; }`), and the Linux x86_64
    // rt_sigaction(2) ABI indeed takes 4 arguments (signum, act, oldact, sigsetsize).
    let _ = syscall::syscall4(
        syscall::SYS_RT_SIGACTION,
        17,
        &chld_sa as *const Sigaction as u64,
        0,
        8, // sigsetsize — size of the sa_mask field in bytes (1 * sizeof(u64) = 8)
    );
    let _ = syscall::syscall4(
        syscall::SYS_RT_SIGACTION,
        15,
        &term_sa as *const Sigaction as u64,
        0,
        8, // sigsetsize
    );
}

#[inline]
pub fn take_sigchld() -> bool {
    SIGCHLD_RECEIVED.swap(false, Ordering::AcqRel)
}

#[inline]
pub fn shutdown_requested() -> bool {
    SHUTDOWN_REQUESTED.load(Ordering::Acquire)
}
