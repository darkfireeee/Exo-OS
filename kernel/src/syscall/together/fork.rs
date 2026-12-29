//! # syscall/together/fork.rs — `fork`
//!
//! It is the usual one. What it touches, and what protects it:
//!
//! - the memory of the program, copied page by page: no other thread of it runs, and none starts to as long as the kernel is
//!   shared. Pages that several programs have are counted one by one (`arch/x86_64/together.rs`);
//! - its descriptors, rights, limits and files: a lock each, or atomic;
//! - the numbers of processes and threads, and the table of processes: a process only leaves it alone;
//! - the queue of a processor: its own lock. The child runs once the kernel is not shared any more: a change of task is alone;
//! - the stack of the child: one that is ready. To map a new one, it goes on alone (`kernel_lock::be_alone`).

use crate::arch::x86_64::syscall::SyscallFrame;
use crate::arch::x86_64::together;
use crate::memory::virt::address_space::tlb;
use crate::process::lifecycle::fork::ForkFlags;
use crate::syscall::dispatch::{handle_clone_inplace, handle_fork_like_inplace};
use crate::syscall::numbers::{SYS_CLONE, SYS_FORK};

/// A child that shares nothing with its parent, that does not wait for it, and in whose memory the kernel has nothing to
/// write.
pub fn is_plain(nr: u64, flags: u64) -> bool {
    const CLONE_CHILD_CLEARTID: u64 = 0x0020_0000;
    const CLONE_CHILD_SETTID: u64 = 0x0100_0000;
    const SIGNAL: u64 = 0xFF;
    nr == SYS_FORK || nr == SYS_CLONE && flags & !(SIGNAL | CLONE_CHILD_CLEARTID | CLONE_CHILD_SETTID) == 0
}

pub fn call(frame: &SyscallFrame) -> Option<i64> {
    if !tlb::runs_only_here(together::memory()?.pml4_phys()) {
        return None;
    }
    Some(if frame.rax == SYS_FORK { handle_fork_like_inplace(frame, ForkFlags::default()) } else { handle_clone_inplace(frame) })
}
