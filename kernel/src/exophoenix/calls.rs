//! How the system call of a program goes on, once the kernel has given it up in its middle.

use crate::arch::x86_64::syscall::SyscallFrame;
use crate::fs::exofs::cache::blob_cache::was_undone_for;
use crate::process::core::pcb::ProcessControlBlock;
use crate::process::core::tcb::ProcessThread;
use crate::process::lifecycle::{exec, fork, next_program};
use crate::process::signal;
use crate::syscall::fs_bridge::special::byte_queue;
use crate::syscall::numbers::*;
use crate::syscall::progress::{self, Far};

/// Faults of the same thread, each one less than [`IN_A_ROW_NS`] after the one before. A processor that is stuck is only found
/// after a second.
const IN_A_ROW_NS: u64 = 3_000_000_000;
/// From this one on, the program is ended.
pub(super) const TOO_MANY: u64 = 4;

/// What becomes of the thread that was at work.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Next {
    /// The interrupt, or the exception, is over: what it has interrupted goes on.
    GoBack,
    /// The system call has failed (`EIO`).
    Fail,
    /// The program makes the same system call again.
    Again,
    /// The call was over: the program gets its result.
    Result,
    /// The call has done what it had to, or a part of it: the program gets this result.
    Give(u64),
    /// A thread of the kernel starts again from its beginning.
    Restart,
    /// The program is ended.
    End,
    /// It was ending: it goes away without giving anything back.
    Bury,
    /// The former program is gone: the process becomes the next one (`execve`).
    Become,
}

impl Next {
    pub fn describe(self) -> &'static str {
        match self {
            Self::GoBack => "interruption abandonnée",
            Self::Fail => "appel abandonné, programme prévenu",
            Self::Again => "appel recommencé",
            Self::Result | Self::Give(_) => "appel déjà fini",
            Self::Restart => "tâche du noyau relancée",
            Self::End => "tâche tuée",
            Self::Bury => "fin de tâche abrégée",
            Self::Become => "nouveau programme mis en place",
        }
    }
}

/// How far a system call was when it was given up.
#[derive(Clone, Copy, Default, Debug)]
pub(super) struct Call {
    pub number: u64,
    /// Its result is there.
    pub is_over: bool,
    /// It was about to wait, so it has done nothing yet.
    pub has_waited: bool,
    /// What it had done was undone.
    pub is_undone: bool,
    pub far: Far,
    /// Its process is between two programs.
    pub becomes: bool,
}

/// Whether a system call that has stopped anywhere can simply be made again.
fn can_start_again(call: Call) -> bool {
    match call.number {
        // They only look, or say how things have to be: twice is the same as once.
        SYS_STAT | SYS_FSTAT | SYS_LSTAT | SYS_NEWFSTATAT | SYS_ACCESS | SYS_POLL | SYS_PPOLL | SYS_PREAD64 | SYS_PWRITE64 | SYS_FSYNC | SYS_FDATASYNC
        | SYS_SYNC | SYS_MMAP | SYS_MUNMAP | SYS_MPROTECT | SYS_MADVISE | SYS_BRK | SYS_RT_SIGACTION | SYS_SCHED_YIELD | SYS_NANOSLEEP
        | SYS_CLOCK_NANOSLEEP | SYS_CLOCK_GETTIME | SYS_GETTIMEOFDAY | SYS_GETPID | SYS_GETPPID | SYS_GETTID | SYS_GETUID | SYS_GETGID
        | SYS_GETCWD | SYS_UNAME | SYS_READLINK => true,
        SYS_GETEUID | SYS_GETEGID | SYS_GETPGRP | SYS_GETPGID | SYS_GETSID | SYS_GETGROUPS | SYS_GETRESUID | SYS_GETRESGID | SYS_GETRLIMIT
        | SYS_GETRUSAGE | SYS_SYSINFO | SYS_TIMES | SYS_TIME | SYS_GETPRIORITY | SYS_GETITIMER | SYS_GETCPU | SYS_GETRANDOM | SYS_CLOCK_GETRES
        | SYS_SCHED_GETPARAM | SYS_SCHED_GETSCHEDULER | SYS_SCHED_GETAFFINITY | SYS_SCHED_GET_PRIORITY_MAX | SYS_SCHED_GET_PRIORITY_MIN
        | SYS_SCHED_RR_GET_INTERVAL | SYS_TIMER_GETTIME | SYS_TIMERFD_GETTIME | SYS_GETSOCKNAME | SYS_GETPEERNAME | SYS_MINCORE | SYS_STATFS
        | SYS_FSTATFS | SYS_STATX | SYS_FACCESSAT | SYS_READLINKAT | SYS_RT_SIGPENDING | SYS_PREADV => true,
        // Not those that say how it was before (`umask`, `rt_sigprocmask`): the second time, they would say how it is since the first.
        // Nor `chdir`, that may start from where it has already gone.
        SYS_SETRLIMIT | SYS_SETPRIORITY | SYS_SCHED_SETPARAM | SYS_SCHED_SETSCHEDULER | SYS_SCHED_SETAFFINITY | SYS_FCHDIR | SYS_CHMOD
        | SYS_FCHMOD | SYS_FCHMODAT | SYS_CHOWN | SYS_FCHOWN | SYS_LCHOWN | SYS_FCHOWNAT | SYS_TRUNCATE | SYS_FTRUNCATE | SYS_UTIMENSAT
        | SYS_MSYNC | SYS_FADVISE64 | SYS_SYNC_FILE_RANGE | SYS_SET_TID_ADDRESS | SYS_ARCH_PRCTL | SYS_PWRITEV => true,
        // What they were waiting for has not come yet.
        SYS_READ | SYS_READV | SYS_FUTEX | SYS_WAIT4 | SYS_EPOLL_WAIT | SYS_EPOLL_PWAIT | SYS_ACCEPT | SYS_RECVFROM | SYS_RECVMSG
        | SYS_SELECT | SYS_PSELECT6 | SYS_PAUSE => call.has_waited,
        SYS_FORK | SYS_VFORK | SYS_CLONE | SYS_EXECVE | SYS_OPEN | SYS_OPENAT | SYS_CLOSE => call.is_undone,
        // The same twice. At worst, a descriptor stays open that nobody knows.
        SYS_DUP2 | SYS_DUP3 | SYS_PIPE | SYS_PIPE2 | SYS_SOCKET | SYS_SOCKETPAIR | SYS_EPOLL_CREATE1 | SYS_EVENTFD2 | SYS_TIMERFD_CREATE
        | SYS_SIGNALFD4 | SYS_MEMFD_CREATE | SYS_FLOCK | SYS_PRCTL | SYS_SETPGID => true,
        // They never come back: a program has nothing after them, and would go on with whatever is there.
        SYS_EXIT | SYS_EXIT_GROUP => true,
        // Its registers are changed last (`syscall/dispatch/signals.rs`), and this is no call that may fail.
        SYS_RT_SIGRETURN => true,
        _ => false,
    }
}

pub(super) fn choose(call: Option<Call>, in_a_row: u64) -> Next {
    match call {
        _ if in_a_row >= TOO_MANY => Next::End,
        None => Next::GoBack,
        // What brings the fault back then is in what was prepared for this program: a new kernel would have it from this one.
        Some(call) if call.becomes => if in_a_row < TOO_MANY - 1 { Next::Become } else { Next::End },
        Some(call) if call.is_over => Next::Result,
        Some(Call { far: Far::Moved(count), .. }) => Next::Give(count),
        Some(Call { far: Far::Done, .. }) => Next::Give(0),
        Some(call) if call.far == Far::Nowhere || call.far == Far::Unknown && can_start_again(call) => Next::Again,
        // Nothing says what the program has: neither the former one, nor the new one.
        Some(Call { number: SYS_EXECVE, .. }) => Next::End,
        Some(_) => Next::Fail,
    }
}

/// Counts one more fault of this thread. Returns how many in a row.
pub(super) fn one_more(faults: &mut u64, now_ns: u64) -> u64 {
    // The number is in the last byte, and the time in the others.
    const NUMBER: u64 = 0xFF;
    let (count, last) = (*faults & NUMBER, *faults & !NUMBER);
    let count = if count != 0 && now_ns.saturating_sub(last) < IN_A_ROW_NS { (count + 1).min(NUMBER) } else { 1 };
    *faults = now_ns & !NUMBER | count;
    count
}

/// How a program goes on that will never come back to this kernel.
pub(super) enum GoesOn {
    MakesItAgain,
    /// The call is over for it, with this result.
    With(u64),
    Never,
}

/// For a program whose system call was stopped for good. `has_waited`: it was asleep.
///
/// # Safety
/// `call` has the registers of `own`, that is in a system call. The processor is alone in the kernel.
pub(super) unsafe fn how_it_goes_on(call: *mut SyscallFrame, own: &ProcessThread, pcb: &ProcessControlBlock, has_waited: bool) -> GoesOn {
    // SAFETY: caller's contract.
    if unsafe { (*call).rax } == SYS_CLOSE && !is_still_open(unsafe { (*call).rdi }, pcb) {
        // What is left to do goes with this kernel.
        return GoesOn::With(0);
    }
    // SAFETY: as above.
    let stopped = unsafe {
        let (number, was_over) = ((*call).rax, (*call).is_over());
        let is_undone = !was_over && undo(call, own, pcb);
        Call { number, is_over: (*call).is_over(), has_waited, is_undone, far: far_of(&*call, own), becomes: next_program::is_under_way(pcb) }
    };
    match choose(Some(stopped), 1) {
        Next::Again => GoesOn::MakesItAgain,
        // SAFETY: as above.
        Next::Result => GoesOn::With(unsafe { (*call).rax }),
        Next::Give(result) => GoesOn::With(result),
        Next::Fail => GoesOn::With(crate::syscall::errno::EIO as u64),
        _ => GoesOn::Never,
    }
}

/// How far the call of this thread is, once what it was changing is undone or whole.
pub(super) fn far_of(call: &SyscallFrame, own: &ProcessThread) -> Far {
    match progress::of(call) {
        Far::InItsStep => match was_undone_for(own.tid.0.into()) {
            Some(true) => Far::Nowhere,
            Some(false) => Far::Done,
            None => Far::Unsure,
        },
        Far::Moving => match byte_queue::moved_for(own.tid.0.into()) {
            Some(0) => Far::Nowhere,
            Some(count) => Far::Moved(count),
            None => Far::Unsure,
        },
        far => far,
    }
}

fn is_still_open(number: u64, pcb: &ProcessControlBlock) -> bool {
    i32::try_from(number).is_ok_and(|number| pcb.files.lock().get(number).is_some())
}

/// Undoes what others would see of a system call that has stopped anywhere.
///
/// # Safety
/// `frame` has the registers of this call, that `own` has made. The processor is alone in the kernel.
pub(super) unsafe fn undo(frame: *mut SyscallFrame, own: &ProcessThread, pcb: &ProcessControlBlock) -> bool {
    const CLONE_THREAD: u64 = 0x10000;
    signal::wait::undo_temporary_mask(own);
    // SAFETY: caller's contract.
    let frame = unsafe { &mut *frame };
    match frame.rax {
        SYS_EXECVE => exec::undo(own, pcb),
        // Two threads would have the same stack.
        SYS_CLONE if frame.rdi & CLONE_THREAD != 0 => false,
        // It knows the file that it has made. At worst, a descriptor stays open that nobody knows.
        SYS_OPEN | SYS_OPENAT => true,
        SYS_CLOSE => {
            // If the number is gone already, it knows what is left to do.
            let is_known = own.closing.lock().is_some_and(|closing| u64::from(closing.number) == frame.rdi);
            if !is_known && !is_still_open(frame.rdi, pcb) {
                frame.rax = 0;
                frame.set_over();
            }
            !frame.is_over()
        }
        SYS_FORK | SYS_CLONE | SYS_VFORK => match fork::undo(own) {
            fork::Half::Nothing => true,
            fork::Half::Child(child) => {
                // It has the memory of its parent, that must not go on before it.
                if frame.rax != SYS_VFORK {
                    frame.rax = u64::from(child.0);
                    frame.set_over();
                }
                false
            }
        },
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stopped(number: u64) -> Option<Call> {
        Some(Call { number, ..Call::default() })
    }

    #[test]
    fn a_call_is_only_made_again_if_that_changes_nothing() {
        for call in [SYS_STAT, SYS_FSYNC, SYS_MUNMAP, SYS_NANOSLEEP, SYS_GETSID, SYS_GETRLIMIT, SYS_CHMOD, SYS_FTRUNCATE, SYS_DUP2, SYS_PIPE] {
            assert_eq!(choose(stopped(call), 1), Next::Again);
        }
        // Bytes may be gone, or written, or a child made.
        for call in [SYS_READ, SYS_WRITE, SYS_FORK, SYS_WAIT4, SYS_RENAME, SYS_CLOSE, SYS_OPEN] {
            assert_eq!(choose(stopped(call), 1), Next::Fail, "{call}");
        }
        // They say how it was before, move something from where it is, or tell somebody: unless the call says how far it is. A copy of
        // the end of a pipe that nobody knows would keep it open for ever.
        for call in [SYS_UMASK, SYS_RT_SIGPROCMASK, SYS_SIGALTSTACK, SYS_LSEEK, SYS_CHDIR, SYS_KILL, SYS_DUP, SYS_GETSOCKOPT, SYS_PREADV2, SYS_ALARM] {
            assert_eq!(choose(stopped(call), 1), Next::Fail, "{call}");
        }
        // It was about to sleep: nothing has come yet. A pipe may have taken a part of what is written.
        let asleep = |number| Some(Call { number, has_waited: true, ..Call::default() });
        assert_eq!(choose(asleep(SYS_READ), 1), Next::Again);
        assert_eq!(choose(asleep(SYS_WRITE), 1), Next::Fail);
        for call in [SYS_FORK, SYS_EXECVE] {
            assert_eq!(choose(Some(Call { number: call, is_undone: true, ..Call::default() }), 1), Next::Again);
        }
    }

    /// An `exit` that fails would let the program run on after its end.
    #[test]
    fn what_never_comes_back_does_not_fail() {
        for call in [SYS_EXIT, SYS_EXIT_GROUP, SYS_RT_SIGRETURN] {
            assert_eq!(choose(stopped(call), 1), Next::Again);
            assert_eq!(choose(stopped(call), TOO_MANY), Next::End);
        }
    }

    /// A pipe has given its bytes: they are not lost, and not asked for twice.
    #[test]
    fn bytes_that_have_moved_are_told() {
        let knows = |number, far| Some(Call { number, far, ..Call::default() });
        for call in [SYS_READ, SYS_WRITE] {
            assert_eq!(choose(knows(call, Far::Nowhere), 1), Next::Again);
            assert_eq!(choose(knows(call, Far::Moved(300)), 1), Next::Give(300));
        }
    }

    /// A read has moved its place in the file, then has waited for the disk: made again, it would skip what it has not given.
    #[test]
    fn a_call_that_is_half_done_fails() {
        for number in [SYS_READ, SYS_STAT] {
            let call = Call { number, has_waited: true, ..Call::default() };
            assert_eq!(choose(Some(call), 1), Next::Again);
            assert_eq!(choose(Some(Call { far: Far::Unsure, ..call }), 1), Next::Fail);
        }
    }

    /// The name is gone: to remove it again would say that it was never there.
    #[test]
    fn a_change_that_is_made_is_a_success() {
        for number in [SYS_UNLINK, SYS_RENAME, SYS_MKDIR, SYS_RMDIR] {
            let stopped = |far| choose(Some(Call { number, far, ..Call::default() }), 1);
            assert_eq!([Far::Nowhere, Far::Done, Far::Unknown].map(stopped), [Next::Again, Next::Give(0), Next::Fail]);
        }
    }

    #[test]
    fn the_result_that_is_there_is_not_lost() {
        assert_eq!(choose(Some(Call { number: SYS_READ, is_over: true, ..Call::default() }), 1), Next::Result);
        assert_eq!(choose(None, 1), Next::GoBack);
    }

    #[test]
    fn half_of_a_new_program_never_runs() {
        assert_eq!(choose(stopped(SYS_EXECVE), 1), Next::End);
        // All of the new one is there: it takes its place. If that fails each time, it is not worth a new kernel.
        let becomes = Some(Call { number: SYS_EXECVE, becomes: true, ..Call::default() });
        assert!((1..TOO_MANY - 1).all(|times| choose(becomes, times) == Next::Become));
        assert_eq!(choose(becomes, TOO_MANY - 1), Next::End);
    }

    #[test]
    fn a_program_that_never_stops_is_ended() {
        let mut faults = 0;
        let step = IN_A_ROW_NS / 2;
        let counts: alloc::vec::Vec<u64> = (1..=TOO_MANY).map(|i| one_more(&mut faults, i * step)).collect();
        assert_eq!(counts, (1..=TOO_MANY).collect::<alloc::vec::Vec<_>>());
        assert_eq!(choose(stopped(SYS_STAT), TOO_MANY), Next::End);
        assert_eq!(choose(None, TOO_MANY), Next::End);
        // One that has worked meanwhile starts from the beginning.
        assert_eq!(one_more(&mut faults, TOO_MANY * step + IN_A_ROW_NS), 1);
    }
}
