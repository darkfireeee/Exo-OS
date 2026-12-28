//! # syscall/together — System calls that several processors make at the same time
//!
//! The rest of the kernel expects to be alone (`arch/x86_64/smp/kernel_lock.rs`). The calls of this folder share it:
//! each one says what it touches, and why this stands several processors. One that has to sleep is alone from then on
//! (`kernel_lock::be_alone`). Whenever something else is out of the ordinary, they answer `None`: nothing has changed,
//! and the call starts again alone.

mod files;
mod fork;
mod memory;
mod messages;
mod names;
mod net;

pub use files::close_at_the_end;

use crate::arch::x86_64::smp::kernel_lock::share;
use crate::arch::x86_64::syscall::SyscallFrame;
use crate::syscall::numbers::*;

/// Same as [`try_together`] for `fork`, that needs the registers of the program.
#[inline]
pub fn try_fork(frame: &SyscallFrame) -> Option<i64> {
    if !fork::is_plain(frame.rax, frame.rdi) {
        return None;
    }
    let _together = share();
    fork::call(frame)
}

/// The answer of a call, or `None` if it has to be made alone. Interrupts must be off, as in any system call.
#[inline]
pub fn try_together(nr: u64, args: [u64; 6], begin: impl FnOnce()) -> Option<i64> {
    let share = || {
        let together = share();
        begin();
        together
    };
    // Decided before the kernel is entered: the calls that are not in the list wait for their turn only once.
    match nr {
        SYS_MMAP if memory::is_ordinary_mmap(&args) => {
            let _together = share();
            memory::mmap(args)
        }
        SYS_MUNMAP | SYS_BRK => {
            let _together = share();
            memory::unmap_or_brk(nr, args)
        }
        SYS_MPROTECT if memory::is_ordinary_mprotect(&args) => {
            let _together = share();
            memory::mprotect(args)
        }
        SYS_READ | SYS_PREAD64 if files::is_ordinary(nr, &args) => {
            let _together = share();
            files::read(nr, args)
        }
        SYS_EXO_IPC_SEND | SYS_EXO_IPC_CALL | SYS_EXO_IPC_RECV | SYS_EXO_IPC_RECV_NB if messages::is_worth_it(nr, &args) => {
            let _together = share();
            messages::call(nr, args)
        }
        SYS_SENDTO | SYS_RECVFROM | SYS_NET_READY if files::is_socket_size(nr, &args) => {
            let _together = share();
            net::call(nr, args)
        }
        SYS_WRITE | SYS_PWRITE64 if files::is_ordinary(nr, &args) => {
            let _together = share();
            files::write(nr, args)
        }
        SYS_OPEN | SYS_OPENAT | SYS_STAT | SYS_LSTAT | SYS_FSTAT | SYS_NEWFSTATAT | SYS_ACCESS | SYS_FACCESSAT
            if names::only_reads(nr, &args) =>
        {
            let _together = share();
            names::call(nr, args)
        }
        SYS_CLOSE => {
            let _together = share();
            files::close(args[0])
        }
        _ => None,
    }
}
