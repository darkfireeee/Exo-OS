//! Where a processor goes back when a piece of work of the kernel is given up (`exophoenix/recovery.rs`).
//!
//! Each interrupt and each exception leaves a [`Landing`] before the registers that it has saved. A system call needs none: its
//! registers are always at the top of the stack of the thread.

use super::frame::ExceptionFrame;
use crate::arch::x86_64::smp::{kernel_lock, percpu};
use crate::arch::x86_64::syscall::SyscallFrame;

/// What the processor had when the interrupt or the exception came. Written by `stubs.rs`, in this order.
#[repr(C)]
pub struct Landing {
    /// That of what was interrupted, 0 if there is none.
    pub former: u64,
    pub held_end: u64,
    pub preempt_depth: u64,
    pub irq_depth: u64,
    /// The processor was already in the kernel.
    pub was_inside: u64,
    pub frame: ExceptionFrame,
}

const _: () = assert!(core::mem::offset_of!(Landing, frame) == 40);

impl Landing {
    /// That of the current work, if it is an interrupt or an exception.
    ///
    /// # Safety
    /// The reference is not used once the interrupt is over.
    pub unsafe fn current() -> Option<&'static mut Self> {
        // SAFETY: written by the stub of an interrupt that is not over.
        unsafe { (percpu::landing() as *mut Self).as_mut() }
    }

    /// 0 for none.
    pub fn address(landing: &Option<&'static mut Self>) -> u64 {
        landing.as_deref().map_or(0, |landing| core::ptr::from_ref(landing) as u64)
    }

    /// # Safety
    /// [`Self::address`] has given this one, and as for [`Self::current`].
    pub unsafe fn from_address(address: u64) -> Option<&'static mut Self> {
        // SAFETY: caller's contract.
        unsafe { (address as *mut Self).as_mut() }
    }

    /// # Safety
    /// As for [`Self::current`].
    pub unsafe fn former(&self) -> Option<&'static mut Self> {
        // SAFETY: as above, for the one that was interrupted.
        unsafe { (self.former as *mut Self).as_mut() }
    }

    /// The first one of those that follow each other from `landing` on that has interrupted a program. `None` if it is the
    /// kernel all the way.
    ///
    /// # Safety
    /// As for [`Self::current`].
    pub unsafe fn in_a_program(mut landing: Option<&'static mut Self>) -> Option<&'static mut Self> {
        // As many as a stack can hold, if one of them leads anywhere.
        const MOST: usize = crate::process::core::tcb::KSTACK_SIZE / core::mem::size_of::<Landing>();
        for _ in 0..=MOST {
            match landing {
                // SAFETY: caller's contract.
                Some(own) if own.frame.from_kernel() => landing = unsafe { own.former() },
                other => return other,
            }
        }
        None
    }
}

/// A program can open the memory of programs to the kernel (`AC`, by `popf`), as the kernel does for a copy. What it has
/// interrupted finds it again with its flags.
#[inline(always)]
pub(super) fn close_the_memory_of_programs(frame: &ExceptionFrame) {
    const AC: u64 = 1 << 18;
    if frame.rflags & AC != 0 {
        // SAFETY: Ring 0. No copy is under way in this handler.
        unsafe { crate::memory::protection::smap::clac() };
    }
}

/// Called by the stubs: takes the lock of the kernel.
#[no_mangle]
extern "C" fn enter_with_kernel_lock(landing: &mut Landing) -> bool {
    close_the_memory_of_programs(&landing.frame);
    let has_entered = kernel_lock::kernel_lock_enter();
    landing.was_inside = u64::from(!has_entered);
    has_entered
}

/// As [`enter_with_kernel_lock`], for an exception that the kernel itself should never bring: its code may be damaged, that of
/// the lock as well.
#[no_mangle]
extern "C" fn enter_after_a_fault(landing: &mut Landing) -> bool {
    if landing.frame.from_kernel() {
        crate::exophoenix::vote::repair_quietly();
    }
    enter_with_kernel_lock(landing)
}

/// For the handlers that do not take the lock of the kernel, or only later: its owner may be waiting for them, or be
/// what they are about.
#[no_mangle]
extern "C" fn enter_without_kernel_lock(landing: &mut Landing) -> bool {
    close_the_memory_of_programs(&landing.frame);
    landing.was_inside = u64::from(kernel_lock::is_inside());
    false
}

core::arch::global_asm!(
    ".section .text.entry, \"ax\"",
    // The end of all handlers (`stubs.rs`), for the `Landing` in rdi.
    ".global exception_go_back",
    "exception_go_back:",
    "mov  rsp, rdi",
    "test qword ptr [rsp + {cs}], 3",
    "jz   5f",
    "mov  qword ptr gs:[0x70], {leaves}",
    "5:",
    "pop  qword ptr gs:[0x60]",
    "add  rsp, 32",
    "pop  r15",
    "pop  r14",
    "pop  r13",
    "pop  r12",
    "pop  r11",
    "pop  r10",
    "pop  r9",
    "pop  r8",
    "pop  rbp",
    "pop  rdi",
    "pop  rsi",
    "pop  rdx",
    "pop  rcx",
    "pop  rbx",
    "pop  rax",
    // Pop error_code. Then: [rsp+0]=RIP, [rsp+8]=CS, [rsp+16]=RFLAGS
    "add  rsp, 8",
    "test qword ptr [rsp + 8], 3", // CS & 3 != 0 ⇒ return Ring 3
    "jz   2f",
    "mov  gs:[0x50], rax",
    "mov  rax, gs:[0x48]", // kpti_user_cr3
    "test rax, rax",
    "jz   4f",
    "mov  cr3, rax",
    "4:",
    "mov  rax, gs:[0x50]",
    "swapgs",
    "2:",
    "iretq",
    // The end of `syscall_entry_asm`, for the `SyscallFrame` in rdi.
    ".global syscall_go_back",
    "syscall_go_back:",
    "mov  rbx, rdi",
    "jmp  syscall_exit_asm",
    ".section .text",
    cs = const core::mem::offset_of!(Landing, frame) + core::mem::offset_of!(ExceptionFrame, cs),
    leaves = const percpu::door::INTERRUPT_LEAVES,
);

extern "C" {
    fn exception_go_back(landing: *mut Landing) -> !;
    fn syscall_go_back(frame: *mut SyscallFrame) -> !;
}

/// Goes back to what this interrupt or exception has interrupted.
///
/// # Safety
/// Interrupts are off, the stub has nothing left to do, and nothing that runs on this stack is needed any more.
pub unsafe fn go_back(landing: *mut Landing) -> ! {
    // SAFETY: caller's contract.
    unsafe { exception_go_back(landing) }
}

/// Goes back to the program that made this system call.
///
/// # Safety
/// `frame` is that of the current thread, interrupts are off, and nothing that runs on this stack is needed any more.
pub unsafe fn go_back_to_program(frame: *mut SyscallFrame) -> ! {
    // SAFETY: caller's contract.
    unsafe { syscall_go_back(frame) }
}

/// Runs `work` as if nothing was on the stack of the current thread below `argument`, that is there.
///
/// # Safety
/// Interrupts are off, and nothing that runs on this stack, nor below `argument`, is needed any more.
pub unsafe fn run_below<T>(argument: *mut T, work: unsafe extern "C" fn(*mut T) -> !) -> ! {
    // SAFETY: caller's contract. The address that `call` pushes is never used.
    unsafe { core::arch::asm!("mov rsp, rdi", "and rsp, -16", "call {}", "ud2", in(reg) work, in("rdi") argument, options(noreturn)) }
}

/// The registers of the system call that the current thread is in.
pub fn current_call() -> *mut SyscallFrame {
    (percpu::kernel_rsp() - core::mem::size_of::<SyscallFrame>() as u64) as *mut SyscallFrame
}
