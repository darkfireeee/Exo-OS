//! The stack of a thread that has not started yet: as if it had left the processor just before the end of a system call.

use super::record::Registers;
use crate::arch::x86_64::exceptions::landing;
use crate::arch::x86_64::syscall::SyscallFrame;
use crate::scheduler::core::task::ThreadControlBlock;

/// As if the thread had been in a system call, that was about to end, when the processor changed thread.
///
/// # Safety
/// Nobody uses the stack of `task`.
pub(super) unsafe fn prepare_stack(task: &mut ThreadControlBlock, registers: &Registers) {
    /// Direction, traps and privileges are those of any program. As for the return from a signal.
    const FLAGS: u64 = 0x0024_0CD5;
    let &Registers { rax, rbx, rcx, rdx, rsi, rdi, rbp, rsp, r8, r9, r10, r11, r12, r13, r14, r15, rip, rflags } = registers;
    let top = task.kstack_top();
    let call = top - size_of::<SyscallFrame>() as u64;
    let rflags = rflags & FLAGS | 0x202;
    // What `context_switch_asm` takes back: six registers, then where to go. The stack is then as after a `call`.
    let start = (call & !15) - 8;
    // SAFETY: caller's contract: both are inside of the stack.
    unsafe {
        (call as *mut SyscallFrame).write(SyscallFrame {
            rax, r9, r8, r10, rdx, rdi, rsi, rsp, r15, r14, r13, r12, rbx, rbp, r11: rflags, rcx: rip, keeps_all: 1, kept_r11: r11, kept_rcx: rcx,
        });
        (start as *mut u64).write(0);
        (start as *mut u64).sub(1).write(goes_on as *const () as u64);
        (start as *mut u64).sub(7).cast::<[u64; 6]>().write([0; 6]);
    }
    task.kstack_ptr = start - 7 * 8;
}

/// Those of a thread that has never run, from the stack that [`prepare_stack`] or a `fork` has made for it: the kernel may be
/// replaced again before the programs go on. `None`: nothing of the kind is there.
///
/// # Safety
/// Nobody uses the stack of `task`.
pub(super) unsafe fn before_its_start(task: &ThreadControlBlock) -> Option<Registers> {
    extern "C" {
        fn fork_child_trampoline();
    }
    /// What a `fork` puts there: `init_fork_child_kstack_frame`.
    const FORK: u64 = 18 * 8;
    let (top, at) = (task.kstack_top(), task.kstack_ptr);
    let is_there = at.is_multiple_of(8) && at.checked_add(FORK).is_some_and(|end| end <= top && top - at <= 4096);
    if !is_there {
        return None;
    }
    // SAFETY: inside of its stack, that nobody uses.
    let words = unsafe { (at as *const [u64; 18]).read() };
    if words[6] == goes_on as *const () as u64 {
        // SAFETY: as above: [`prepare_stack`] has put it there.
        return Some(super::programs::of_a_call(unsafe { &*((top - size_of::<SyscallFrame>() as u64) as *const SyscallFrame) }));
    }
    let [rbx, rbp, r12, r13, r14, r15, start, rdi, rsi, rdx, r10, r8, r9, rip, _, rflags, rsp, _] = words;
    (start == fork_child_trampoline as *const () as u64).then(|| Registers {
        rax: 0, rbx, rcx: rip, rdx, rsi, rdi, rbp, rsp, r8, r9, r10, r11: rflags, r12, r13, r14, r15, rip, rflags,
    })
}

/// The first thing that such a thread does.
extern "C" fn goes_on() -> ! {
    // As any thread that starts: the one before it has entered the kernel, and this one leaves it. A program that only computes would
    // keep the others out.
    crate::arch::x86_64::smp::kernel_lock::kernel_lock_leave();
    // SAFETY: on its own stack, with interrupts off, as the end of a system call. Its registers are those of `prepare_stack`.
    unsafe { landing::go_back_to_program(landing::current_call()) }
}
