//! The number of a program that has done wrong is given to another one, that has done nothing.

use crate::cores::{child, wait};
use crate::raw::*;
use crate::security_and_phoenix::{free_memory, in_quarantine};
use exo_abi::numbers::{SYS_EXIT_GROUP, SYS_MMAP, SYS_VFORK};
use std::time::Duration;

/// Numbers of processes: they start again after the last one.
const NUMBERS: u64 = 32_768;

/// Starts a process that ends at once, and returns its number.
fn use_a_number() -> Result<u64, String> {
    let pid: i64;
    // SAFETY: the child shares this stack until it ends, so it only runs these instructions: no memory is written.
    unsafe {
        std::arch::asm!(
            "syscall",
            "test rax, rax",
            "jnz 2f",
            "xor edi, edi",
            "mov eax, {exit}",
            "syscall",
            "2:",
            exit = const SYS_EXIT_GROUP,
            inlateout("rax") SYS_VFORK as i64 => pid,
            out("rdi") _, out("rcx") _, out("r11") _,
        );
    }
    if pid <= 0 {
        return Err(format!("vfork: {pid}"));
    }
    wait(pid as u64);
    Ok(pid as u64)
}

/// A program that has done nothing asks for memory that it cannot have, once: exo_shield puts it in quarantine
/// if it has other reasons. Returns 0 if it is still free after a while.
fn innocent() -> i32 {
    let rights = PROT_READ | PROT_WRITE | PROT_EXEC;
    // SAFETY: refused; it would be a new mapping.
    unsafe { syscall6(SYS_MMAP, 0, 4096, rights, MAP_PRIVATE | MAP_ANONYMOUS, u64::MAX, 0) };
    for _ in 0..20 {
        std::thread::sleep(Duration::from_millis(20));
        if in_quarantine() {
            return 1;
        }
    }
    0
}

/// Without any right, tries to change two files of the system.
fn refused_twice() -> i32 {
    // SAFETY: only numbers.
    unsafe { syscall1(SYS_SETUID, 1234) };
    let refused = ["/etc/var38", "/bin/var38"].iter().filter(|path| std::fs::write(path, "x").is_err()).count();
    if refused == 2 { 0 } else { 1 }
}

/// The memory that thousands of processes have used comes back, but for a few reserves.
fn memory_is_back(before: u64) -> Result<(), String> {
    std::thread::sleep(Duration::from_millis(500));
    match before.saturating_sub(free_memory()) >> 20 {
        0..=3 => Ok(()),
        lost => Err(format!("{lost} MiB are lost after {NUMBERS} processes")),
    }
}

pub fn run() -> Result<(), String> {
    /// Free numbers before those of the guilty ones, to see them coming.
    const BEFORE: u64 = 8;
    for _ in 0..2 * BEFORE {
        use_a_number()?;
    }
    // Programs that crash: one reason each, almost enough for the quarantine.
    let mut guilty = Vec::new();
    for _ in 0..3 {
        // SAFETY: address 8 is never mapped: this child dies there.
        guilty.push(child(|| unsafe { (8 as *const i32).read_volatile() })?);
        wait(guilty[guilty.len() - 1]);
        use_a_number()?;
    }
    // One that goes after the files of the system: it also stops just before the quarantine.
    guilty.push(child(refused_twice)?);
    match wait(guilty[guilty.len() - 1]) {
        0 => {}
        status => return Err(format!("the files of the system: status {status:#x}")),
    }
    use_a_number()?;
    std::thread::sleep(Duration::from_millis(300));
    let (first, last) = (guilty[0], guilty[guilty.len() - 1]);
    let mut before = 0;
    let mut seen = 0;
    for turn in 0..NUMBERS + NUMBERS / 4 {
        let number = use_a_number()?;
        // For whoever waits: this takes a minute, more on a slow computer.
        if turn % (NUMBERS / 8) == 0 {
            println!("VAR-38: {turn} of {NUMBERS} processes");
        }
        // The kernel keeps some memory for the next ones: not counted.
        if turn == 1000 {
            before = free_memory();
        }
        // Just before the numbers of the guilty ones: the next programs do something.
        while number < first && number + BEFORE >= first && seen < guilty.len() {
            let pid = child(innocent)?;
            let status = wait(pid);
            if guilty.contains(&pid) {
                seen += 1;
                println!("VAR-38: {pid} serves again");
                if status != 0 {
                    return Err(format!("the program {pid} is punished for another one that had its number: status {status:#x}"));
                }
            }
            if pid > last {
                break;
            }
        }
        if seen != 0 {
            return memory_is_back(before);
        }
    }
    Err(format!("none of the numbers {guilty:?} was given again"))
}
