//! How far the current system call is, for the calls that move bytes from one place to another.
//!
//! If the kernel meets a fault in the middle (`exophoenix/recovery.rs`), nothing says by itself whether bytes have already left
//! a pipe, or have already gone into it. A call that tells it here can be made again, or gets the right result: its program
//! never knows.
//!
//! [`moved`] comes right after the one instruction that makes the bytes belong to the other side.

use crate::arch::x86_64::syscall::SyscallFrame;

/// Where the current call keeps it: 0 if nobody has asked for it, else the number of bytes plus one.
fn place() -> Option<&'static mut u64> {
    if cfg!(test) {
        return None;
    }
    // SAFETY: the current thread is alive.
    let is_program = unsafe { crate::scheduler::core::switch::current_thread_raw().as_ref() }.is_some_and(|thread| !thread.is_kthread() && !thread.is_idle());
    let frame = crate::arch::x86_64::exceptions::landing::current_call();
    // SAFETY: a thread that has a program is in a system call here: its registers are at the top of its stack, and this one is
    // used by nothing else until the call is over.
    is_program.then(|| unsafe { &mut *core::ptr::addr_of_mut!((*frame).kept_r11) })
}

/// This call tells each byte that it moves from now on. None so far.
#[inline]
pub fn begin() {
    if let Some(place) = place() {
        *place = 1;
    }
}

/// The call goes another way, that may not tell.
#[inline]
pub fn forget(frame: &mut SyscallFrame) {
    if frame.keeps_all == 0 {
        frame.kept_r11 = 0;
    }
}

/// `count` more bytes have changed side.
#[inline]
pub fn moved(count: usize) {
    if let Some(place) = place().filter(|place| **place != 0) {
        *place += count as u64;
    }
}

/// How many bytes a call that was given up has moved. `None` if it did not tell.
pub fn of(frame: &SyscallFrame) -> Option<u64> {
    if frame.keeps_all == 0 { frame.kept_r11.checked_sub(1) } else { None }
}
