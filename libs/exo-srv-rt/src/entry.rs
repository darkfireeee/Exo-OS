//! SysV x86-64 entry (`_exo_ring1_entry`) and signal restorer (`__exo_sigreturn_trampoline`)
//! assembly stubs for Ring 1 `#![no_std]` servers and drivers (`x86_64-exo-userspace.json`).

#[cfg(all(target_arch = "x86_64", not(test)))]
core::arch::global_asm!(
    ".global __exo_sigreturn_trampoline",
    ".type __exo_sigreturn_trampoline, @function",
    "__exo_sigreturn_trampoline:",
    "mov rax, 15", // SYS_RT_SIGRETURN
    "syscall",
    "ud2",
);

#[cfg(all(target_arch = "x86_64", target_os = "none"))]
core::arch::global_asm!(
    ".section .text._exo_ring1_entry,\"ax\",@progbits",
    ".hidden __ehdr_start",
    ".global _exo_ring1_entry",
    ".type _exo_ring1_entry, @function",
    "_exo_ring1_entry:",
    "xor ebp, ebp",
    "and rsp, -16",
    // The value that the kernel has drawn for this program: no function has run with another one.
    "mov rax, fs:[0x28]",
    "mov [rip + {guard}], rax",
    // The kernel gives `init` a word there. Twice, to keep the stack aligned.
    "push rdi",
    "push rdi",
    "lea rdi, [rip + __ehdr_start]",
    "call {settle}",
    "pop rdi",
    "pop rdi",
    "call _start",
    "ud2",
    guard = sym start::__stack_chk_guard,
    settle = sym start::settle,
);

/// What a program does before its first line.
#[cfg(all(target_arch = "x86_64", target_os = "none"))]
mod start {
    use core::sync::atomic::AtomicU64;

    /// Between the arrays of a function and its return address (`-Z stack-protector=strong`).
    #[no_mangle]
    pub static __stack_chk_guard: AtomicU64 = AtomicU64::new(0);

    /// A function has written past an array of its stack: nothing of this program can be trusted, not even to say it.
    #[no_mangle]
    pub extern "C" fn __stack_chk_fail() -> ! {
        // SAFETY: stops the program.
        unsafe { core::arch::asm!("ud2", options(noreturn, nomem, nostack)) }
    }

    const PT_DYNAMIC: u32 = 2;
    const PT_GNU_RELRO: u32 = 0x6474_E552;
    const DT_RELRSZ: u64 = 35;
    const DT_RELR: u64 = 36;

    /// Puts the real addresses in the constants, then closes them. The kernel has drawn the place of the program: the linker
    /// did not know it, and lists the words to change in the format of `.relr.dyn` (see `high_half.rs` in the kernel).
    ///
    /// # Safety
    /// Called once, before all the rest, with the place of the ELF header of this program.
    pub unsafe extern "C" fn settle(base: *mut u8) {
        // SAFETY: the header, the list and the words that it names come from the linker, for this very image.
        unsafe {
            let word = |at: usize| base.add(at).cast::<u64>().read_unaligned();
            let headers = word(32) as usize;
            let count = base.add(56).cast::<u16>().read_unaligned() as usize;
            let (mut dynamic, mut constants) = (0, (0, 0));
            for header in (0..count).map(|i| headers + i * 56) {
                match base.add(header).cast::<u32>().read_unaligned() {
                    PT_DYNAMIC => dynamic = word(header + 16) as usize,
                    PT_GNU_RELRO => constants = (word(header + 16), word(header + 40)),
                    _ => {}
                }
            }
            let (mut list, mut size) = (0, 0);
            while dynamic != 0 && word(dynamic) != 0 {
                match word(dynamic) {
                    DT_RELR => list = word(dynamic + 8) as usize,
                    DT_RELRSZ => size = word(dynamic + 8) as usize,
                    _ => {}
                }
                dynamic += 16;
            }
            let grow = |at: usize| {
                let pointer = base.add(at).cast::<u64>();
                pointer.write_unaligned(pointer.read_unaligned().wrapping_add(base as u64));
            };
            let mut next = 0;
            for entry in (0..size / 8).map(|i| word(list + i * 8)) {
                if entry & 1 == 0 {
                    grow(entry as usize);
                    next = entry as usize + 8;
                } else {
                    let mut bits = entry >> 1;
                    while bits != 0 {
                        grow(next + bits.trailing_zeros() as usize * 8);
                        bits &= bits - 1;
                    }
                    next += 63 * 8;
                }
            }
            // From now on, nobody can point a call elsewhere.
            const PROT_READ: u64 = 1;
            let length = constants.1.next_multiple_of(4096);
            if length != 0 && exo_abi::syscall3(exo_abi::SYS_MPROTECT, base as u64 + constants.0, length, PROT_READ) < 0 {
                __stack_chk_fail();
            }
        }
    }
}

#[cfg(all(target_arch = "x86_64", not(test)))]
extern "C" {
    fn __exo_sigreturn_trampoline();
}

/// Address of the signal-return trampoline to store in `sigaction.sa_restorer`.
#[inline]
pub fn sigreturn_trampoline() -> u64 {
    #[cfg(all(target_arch = "x86_64", not(test)))]
    {
        __exo_sigreturn_trampoline as *const () as u64
    }
    #[cfg(not(all(target_arch = "x86_64", not(test))))]
    {
        0
    }
}
