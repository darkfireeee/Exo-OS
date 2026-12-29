//! A signal can come between any two instructions of a program, which must find every register as it left it.

use crate::raw::*;
use exo_abi::numbers::SYS_SETITIMER;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

const SIGALRM: u64 = 14;
const ALARMS_WANTED: usize = 300;
const NAMES: [&str; 15] = ["rax", "rbx", "rcx", "rdx", "rsi", "rdi", "rbp", "r8", "r9", "r10", "r11", "r12", "r13", "r14", "r15"];

static ALARMS: AtomicUsize = AtomicUsize::new(0);

extern "C" fn count(_signal: i32) {
    ALARMS.fetch_add(1, Ordering::SeqCst);
}

/// Gives a number to each register, and looks at them `turns` times. Returns what they hold if one has
/// changed.
pub fn hold(turns: u64) -> Option<[u64; 15]> {
    let mut found = [0u64; 15];
    let lost: u64;
    // SAFETY: every register is declared as lost, but `rbx` and `rbp`, that are put back. The stack ends
    // where it started, and `found` has room for the fifteen registers.
    unsafe {
        std::arch::asm!(
            "push rbx", "push rbp", "push rdi", "push rsi",
            "mov rax, 0x10000", "mov rbx, 0x10001", "mov rcx, 0x10002", "mov rdx, 0x10003", "mov rsi, 0x10004",
            "mov rdi, 0x10005", "mov rbp, 0x10006", "mov r8, 0x10007", "mov r9, 0x10008", "mov r10, 0x10009",
            "mov r11, 0x1000a", "mov r12, 0x1000b", "mov r13, 0x1000c", "mov r14, 0x1000d", "mov r15, 0x1000e",
            "2:",
            "cmp rax, 0x10000", "jne 3f", "cmp rbx, 0x10001", "jne 3f", "cmp rcx, 0x10002", "jne 3f",
            "cmp rdx, 0x10003", "jne 3f", "cmp rsi, 0x10004", "jne 3f", "cmp rdi, 0x10005", "jne 3f",
            "cmp rbp, 0x10006", "jne 3f", "cmp r8, 0x10007", "jne 3f", "cmp r9, 0x10008", "jne 3f",
            "cmp r10, 0x10009", "jne 3f", "cmp r11, 0x1000a", "jne 3f", "cmp r12, 0x1000b", "jne 3f",
            "cmp r13, 0x1000c", "jne 3f", "cmp r14, 0x1000d", "jne 3f", "cmp r15, 0x1000e", "jne 3f",
            "dec qword ptr [rsp]", "jnz 2b",
            "xor eax, eax", "jmp 4f",
            "3:",
            "xchg rax, [rsp + 8]",
            "mov [rax + 8], rbx", "mov [rax + 16], rcx", "mov [rax + 24], rdx", "mov [rax + 32], rsi",
            "mov [rax + 40], rdi", "mov [rax + 48], rbp", "mov [rax + 56], r8", "mov [rax + 64], r9",
            "mov [rax + 72], r10", "mov [rax + 80], r11", "mov [rax + 88], r12", "mov [rax + 96], r13",
            "mov [rax + 104], r14", "mov [rax + 112], r15",
            "mov rcx, [rsp + 8]", "mov [rax], rcx",
            "mov eax, 1",
            "4:",
            "pop rsi", "pop rdi", "pop rbp", "pop rbx",
            inout("rdi") found.as_mut_ptr() => _,
            inout("rsi") turns => _,
            out("rax") lost, out("rcx") _, out("rdx") _, out("r8") _, out("r9") _, out("r10") _,
            out("r11") _, out("r12") _, out("r13") _, out("r14") _, out("r15") _,
        );
    }
    (lost != 0).then_some(found)
}

pub fn run() -> Result<(), String> {
    let action = |handler: u64| KernelSigAction {
        sa_handler: handler,
        sa_flags: SA_RESTORER,
        sa_restorer: sigreturn_trampoline as *const () as usize as u64,
        sa_mask: 0,
    };
    let handle = |handler: u64| {
        let action = action(handler);
        // SAFETY: `action` is complete, and lives during the call.
        unsafe { syscall4(SYS_RT_SIGACTION, SIGALRM, &raw const action as u64, 0, 8) }
    };
    // Interval, then first time: seconds and microseconds.
    let every = |us: i64| {
        let timer = [0i64, us, 0, us];
        // SAFETY: as above.
        unsafe { syscall3(SYS_SETITIMER, 0, &raw const timer as u64, 0) }
    };
    let ready = (handle(count as *const () as usize as u64), every(1000));
    if ready != (0, 0) {
        return Err(format!("rt_sigaction, setitimer: {ready:?}"));
    }
    let began = Instant::now();
    let lost = loop {
        let lost = hold(200_000);
        if lost.is_some() || ALARMS.load(Ordering::SeqCst) >= ALARMS_WANTED || began.elapsed() > Duration::from_secs(60) {
            break lost;
        }
    };
    every(0);
    // The last one may still be on its way.
    std::thread::sleep(Duration::from_millis(5));
    handle(0);
    if let Some(found) = lost {
        let changed = |at: &usize| found[*at] != 0x10000 + *at as u64;
        let names: Vec<_> = (0..15).filter(changed).map(|at| format!("{}={:#x}", NAMES[at], found[at])).collect();
        return Err(format!("after {} signals: {}", ALARMS.load(Ordering::SeqCst), names.join(", ")));
    }
    match ALARMS.load(Ordering::SeqCst) {
        ALARMS_WANTED.. => Ok(()),
        few => Err(format!("only {few} signals in a minute")),
    }
}
