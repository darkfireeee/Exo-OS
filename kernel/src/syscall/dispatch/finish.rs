//! # syscall/dispatch/finish.rs — The end of a system call: signals, preemption

use super::signals::check_and_deliver_signals;
use crate::arch::x86_64::smp::kernel_lock::{kernel_lock_enter, kernel_lock_leave};
use crate::arch::x86_64::syscall::SyscallFrame;
use crate::scheduler::core::switch::current_thread_raw;
use crate::syscall::numbers::{EFAULT, EIO, ENOMEM};

/// The end of a call that goes back to the program that made it. Usually nothing waits: the lock is given back first,
/// for the other processors.
pub(super) fn finish(frame: &mut SyscallFrame, effective_nr: u64) {
    frame.set_over();
    if matches!(frame.rax as i64, EIO | ENOMEM | EFAULT) {
        crate::exophoenix::vote::something_has_failed();
    }
    // SAFETY: the current thread is alive.
    let is_expected = unsafe { current_thread_raw().as_ref() }.is_none_or(|tcb| tcb.has_signal_pending() || tcb.need_resched());
    if is_expected {
        kernel_lock_enter();
        post_dispatch_inner(frame, true, Some(effective_nr));
    } else {
        // Interrupts are off until the program goes on: what comes now interrupts it as soon as it does.
        kernel_lock_leave();
    }
}

/// The end of a `fork` that shared the kernel. The parent goes on: its child waits for its turn, like anybody else.
pub(super) fn finish_fork(frame: &mut SyscallFrame) {
    frame.set_over();
    // SAFETY: the current thread is alive.
    if unsafe { current_thread_raw().as_ref() }.is_none_or(|tcb| tcb.has_signal_pending()) {
        kernel_lock_enter();
        post_dispatch_defer_resched(frame);
    } else {
        kernel_lock_leave();
    }
}

/// Actions performed after each dispatch.
#[inline]
pub fn post_dispatch(frame: &mut SyscallFrame) {
    post_dispatch_inner(frame, true, None);
}

#[inline]
pub fn post_dispatch_defer_resched(frame: &mut SyscallFrame) {
    post_dispatch_inner(frame, false, None);
}

#[inline]
fn post_dispatch_inner(frame: &mut SyscallFrame, allow_resched: bool, call: Option<u64>) {
    frame.set_over();
    // ── Pending signal delivery (RULE SIGNAL-01) ─────────────────────────
    check_and_deliver_signals(frame, call);

    // ── Preemption requested upon syscall return ──────────────────────────
    if allow_resched {
        unsafe {
            let _ = crate::scheduler::core::switch::schedule_current_if_needed();
        }
    }
}
