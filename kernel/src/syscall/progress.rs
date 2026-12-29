//! How far the current system call is, for the calls that change something in one step.
//!
//! If the kernel meets a fault in the middle (`exophoenix/recovery.rs`), nothing says by itself whether bytes have already left
//! a pipe, or whether a name has already gone. A call that tells it here can be made again, or gets the right result: its
//! program never knows.
//!
//! [`moved`] or [`done`] comes right after the one step that makes the change real, and [`changing`] before a step that is more
//! than one instruction.

use crate::arch::x86_64::syscall::SyscallFrame;

/// The call was only looked at so far: its number, and whether it is allowed. `syscall_entry_asm` starts with it.
const NOT_BEGUN: u64 = u64::MAX;
const DONE: u64 = u64::MAX - 1;
const UNSURE: u64 = u64::MAX - 2;
/// In the step that makes the change real: whoever made the step knows whether it was undone.
const CHANGING: u64 = u64::MAX - 3;
/// Bytes are about to change side, or have just done it: what they come from knows (`fs_bridge/special/byte_queue.rs`).
const MOVING: u64 = u64::MAX - 4;
/// Nobody tells how far it is.
const UNKNOWN: u64 = 0;

/// What is known of a call that was given up.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Far {
    /// It did not tell.
    #[default]
    Unknown,
    /// It has said that nobody could tell.
    Unsure,
    /// It was in its one step, that is either undone or whole ([`changing`]).
    InItsStep,
    /// Bytes were about to change side, or have just done it.
    Moving,
    /// It has changed nothing yet.
    Nowhere,
    /// So many bytes have changed side.
    Moved(u64),
    /// What was asked for is done, and its result is 0.
    Done,
}

/// Where the current call keeps it: one of the above, or the number of bytes plus one.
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

/// This call tells each change that it makes from now on. None so far.
#[inline]
pub fn begin() {
    if let Some(place) = place() {
        *place = 1;
    }
}

/// What the current call does from now on is not told.
#[inline]
pub fn untold() {
    if let Some(place) = place() {
        *place = UNKNOWN;
    }
}

/// The current call changes several things one after the other: from now on it can neither be made again, nor be said done.
#[inline]
pub fn unsure() {
    if let Some(place) = place() {
        *place = UNSURE;
    }
}

/// The step that makes the change real has begun, and what undoes it is ready. It is over before [`done`] says so: a call that is
/// given up in between has done all, unless its step was undone.
#[inline]
pub fn changing() {
    if let Some(place) = place().filter(|place| **place == 1) {
        *place = CHANGING;
    }
}

/// The call begins, or goes another way, that may not tell.
#[inline]
pub fn forget(frame: &mut SyscallFrame) {
    use exo_abi::numbers::*;
    if frame.keeps_all == 0 {
        // From the door on, they change nothing before they say so.
        let tells = matches!(
            frame.rax,
            SYS_RENAME | SYS_MKDIR | SYS_RMDIR | SYS_LINK | SYS_UNLINK | SYS_SYMLINK | SYS_MKDIRAT | SYS_UNLINKAT | SYS_RENAMEAT | SYS_LINKAT
                | SYS_SYMLINKAT | SYS_RENAMEAT2 | SYS_WAIT4 | SYS_UMASK | SYS_CHDIR | SYS_LSEEK | SYS_RT_SIGPROCMASK | SYS_KILL | SYS_TKILL
                | SYS_TGKILL | SYS_DUP | SYS_FCNTL
        );
        frame.kept_r11 = if tells { 1 } else { UNKNOWN };
    }
}

/// The change is made, or nothing can stop it: the program will get `result`, whatever happens now.
#[inline]
pub fn gives(result: u64) {
    if let Some(place) = place().filter(|place| **place == 1) {
        *place = result + 1;
    }
}

/// The same for a call that has told nothing so far, and that has nothing left to do.
#[inline]
pub fn ends_with(result: u64) {
    if let Some(place) = place().filter(|place| **place == UNKNOWN) {
        *place = result + 1;
    }
}

/// `count` more bytes have changed side.
#[inline]
pub fn moved(count: usize) {
    if let Some(place) = place().filter(|place| !matches!(**place, UNKNOWN | UNSURE | CHANGING | MOVING | DONE | NOT_BEGUN)) {
        *place += count as u64;
    }
}

/// How many bytes have changed side so far, for a call that tells it.
#[inline]
pub fn so_far() -> Option<u64> {
    place().filter(|place| (1..MOVING).contains(&**place)).map(|place| *place - 1)
}

/// Bytes are about to change side in one write, and [`has_moved`] tells how many have done so in all, right after it. Only for a call
/// that [`so_far`] knows, once what it says is noted somewhere: a fault in between asks for it.
#[inline]
pub fn moves() {
    if let Some(place) = place() {
        *place = MOVING;
    }
}

#[inline]
pub fn has_moved(in_all: u64) {
    if let Some(place) = place().filter(|place| **place == MOVING) {
        *place = in_all + 1;
    }
}

/// What the program has asked for is done. What is left would not be missed.
#[inline]
pub fn done() {
    if let Some(place) = place().filter(|place| !matches!(**place, UNKNOWN | UNSURE | NOT_BEGUN)) {
        *place = DONE;
    }
}

/// How far a call that was given up is.
pub fn of(frame: &SyscallFrame) -> Far {
    if frame.keeps_all != 0 {
        return Far::Unknown;
    }
    match frame.kept_r11 {
        UNKNOWN => Far::Unknown,
        UNSURE => Far::Unsure,
        CHANGING => Far::InItsStep,
        MOVING => Far::Moving,
        NOT_BEGUN | 1 => Far::Nowhere,
        DONE => Far::Done,
        moved => Far::Moved(moved - 1),
    }
}
