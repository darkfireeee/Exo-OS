use core::sync::atomic::{AtomicBool, Ordering};

use super::{log, syscall};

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

    // Kernel requires sigsetsize == 8 (sizeof(u64) signal mask).
    // SAFETY: `chld_sa` is a valid `#[repr(C)]` Sigaction with valid handler and restorer trampoline.
    let rc_chld = unsafe {
        syscall::syscall4(
            syscall::SYS_RT_SIGACTION,
            17,
            &chld_sa as *const Sigaction as u64,
            0,
            8,
        )
    };
    if rc_chld < 0 {
        log::service_error(b"init: rt_sigaction failed ", "SIGCHLD", rc_chld);
    }

    // SAFETY: `term_sa` is a valid `#[repr(C)]` Sigaction with valid handler and restorer trampoline.
    let rc_term = unsafe {
        syscall::syscall4(
            syscall::SYS_RT_SIGACTION,
            15,
            &term_sa as *const Sigaction as u64,
            0,
            8,
        )
    };
    if rc_term < 0 {
        log::service_error(b"init: rt_sigaction failed ", "SIGTERM", rc_term);
    }
}

#[inline]
pub fn take_sigchld() -> bool {
    SIGCHLD_RECEIVED.swap(false, Ordering::AcqRel)
}

#[inline]
pub fn shutdown_requested() -> bool {
    SHUTDOWN_REQUESTED.load(Ordering::Acquire)
}
