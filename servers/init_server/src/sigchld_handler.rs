use core::sync::atomic::{AtomicBool, AtomicU8, Ordering};

use super::{log, syscall};

static SIGCHLD_RECEIVED: AtomicBool = AtomicBool::new(false);
static STOP_REQUESTED: AtomicU8 = AtomicU8::new(0);

/// How the machine is asked to stop.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Stop {
    PowerOff = 1,
    Restart = 2,
}

const SIGINT: i32 = 2;
const SIGTERM: i32 = 15;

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

/// `SIGTERM` stops the machine, `SIGINT` restarts it, as on Linux after Ctrl-Alt-Del.
extern "C" fn stop_handler(sig: i32) {
    request_stop(if sig == SIGINT { Stop::Restart } else { Stop::PowerOff });
}

pub unsafe fn install_handlers() {
    let chld_sa = Sigaction {
        handler: sigchld_handler as *const () as u64,
        flags: syscall::SA_RESTART | syscall::SA_RESTORER,
        restorer: syscall::sigreturn_trampoline(),
        mask: 0,
    };
    let term_sa = Sigaction {
        handler: stop_handler as *const () as u64,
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

    for (signal, name) in [(SIGTERM, "SIGTERM"), (SIGINT, "SIGINT")] {
        // SAFETY: `term_sa` is a valid `#[repr(C)]` Sigaction with valid handler and restorer trampoline.
        let rc_term = unsafe {
            syscall::syscall4(
                syscall::SYS_RT_SIGACTION,
                signal as u64,
                &term_sa as *const Sigaction as u64,
                0,
                8,
            )
        };
        if rc_term < 0 {
            log::service_error(b"init: rt_sigaction failed ", name, rc_term);
        }
    }
}

#[inline]
pub fn take_sigchld() -> bool {
    SIGCHLD_RECEIVED.swap(false, Ordering::AcqRel)
}

/// Asks the supervision loop to stop the machine.
pub fn request_stop(stop: Stop) {
    STOP_REQUESTED.store(stop as u8, Ordering::Release);
}

/// The request to stop the machine, given once.
pub fn take_stop() -> Option<Stop> {
    match STOP_REQUESTED.swap(0, Ordering::AcqRel) {
        1 => Some(Stop::PowerOff),
        2 => Some(Stop::Restart),
        _ => None,
    }
}
