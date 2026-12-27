//! Memory that runs out, bombs, and what the kernel writes in a program.

use crate::raw::*;
use std::os::fd::AsRawFd;
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};
use super::SELF_BIN;

/// Maps and writes memory until `limit` bytes, or as much as the system gives.
pub(super) fn take_memory(limit: u64) -> u64 {
    let mut taken = 0;
    while taken < limit {
        let chunk = (limit - taken).min(16 << 20);
        let flags = MAP_PRIVATE | MAP_ANONYMOUS;
        let base = unsafe { syscall6(SYS_MMAP, 0, chunk, PROT_READ | PROT_WRITE, flags, u64::MAX, 0) };
        if base <= 0 {
            break;
        }
        for page in (0..chunk).step_by(4096) {
            // SAFETY: inside the mapping that was just made.
            unsafe { ((base as u64 + page) as *mut u64).write_volatile(page | 1) };
        }
        taken += chunk;
    }
    taken
}

/// Words of `struct sysinfo`, whose unit is in the low half of the word 13.
pub(super) const TOTAL: usize = 4;
const FREE: usize = 5;

pub(super) fn memory(word: usize) -> u64 {
    let mut info = [0u64; 32];
    // SAFETY: larger than what the kernel writes.
    unsafe { syscall1(SYS_SYSINFO, info.as_mut_ptr() as u64) };
    info[word] * (info[13] & 0xFFFF_FFFF)
}

pub(crate) fn free_memory() -> u64 {
    memory(FREE)
}

pub(super) fn spawn_helper(args: &[&str]) -> Result<std::process::Child, String> {
    Command::new(SELF_BIN).arg("--sec-helper").args(args).spawn().map_err(|e| format!("spawn {args:?}: {e}"))
}

/// `vfork` copies the page tables of the program that asks: this one has grown with all the tests before, and
/// 32,768 copies would take three times longer than those of a new program.
pub(super) fn test_var38_numbers_in_a_small_program() -> Result<(), String> {
    let status = spawn_helper(&["sec-tier", "VAR-38"])?.wait().map_err(|e| format!("wait: {e}"))?;
    if status.success() { Ok(()) } else { Err(format!("{status}: see the line before")) }
}

pub(super) fn test_var23_a_program_that_takes_all_memory_dies_alone() -> Result<(), String> {
    let _ = std::fs::remove_file("/tmp/var23-end");
    let before = free_memory();
    let mut bystander = spawn_helper(&["sec-var23-bystander"])?;
    for hog in ["sec-var23-hog", "sec-var23-sly-hog", "sec-var23-hog", "sec-var23-sly-hog"] {
        let status = spawn_helper(&[hog])?.wait().map_err(|e| format!("wait: {e}"))?;
        if status.code().is_some() {
            return Err(format!("{hog} should be killed by a signal: {status}"));
        }
        if let Some(status) = bystander.try_wait().map_err(|e| format!("try_wait: {e}"))? {
            return Err(format!("the small program died too: {status}"));
        }
    }
    std::fs::write("/tmp/var23-end", "x").map_err(|e| format!("write after the attack: {e}"))?;
    let status = bystander.wait().map_err(|e| format!("wait: {e}"))?;
    let _ = std::fs::remove_file("/tmp/var23-end");
    if !status.success() {
        return Err(format!("the small program: {status}"));
    }
    let lost = before.saturating_sub(free_memory());
    if lost > 32 << 20 {
        return Err(format!("{} MiB never came back", lost >> 20));
    }
    Ok(())
}

pub(super) fn test_var24_memory_comes_back_before_the_parent_asks() -> Result<(), String> {
    let before = free_memory();
    if before < 256 << 20 {
        return Err(format!("only {before} bytes free before the attack"));
    }
    let share = before / 3;
    // Together, the dead children hold more than there is.
    let mut children = Vec::new();
    for turn in 0..5 {
        let done = format!("/tmp/var24-{turn}");
        let _ = std::fs::remove_file(&done);
        children.push(spawn_helper(&["sec-var23-hog", &share.to_string(), &done])?);
        let deadline = Instant::now() + Duration::from_secs(20);
        while !std::path::Path::new(&done).exists() || free_memory() + (64 << 20) < before {
            if Instant::now() > deadline {
                return Err(format!("child {turn} is dead, and its memory is still taken"));
            }
            thread::sleep(Duration::from_millis(20));
        }
        let _ = std::fs::remove_file(&done);
    }
    for mut child in children {
        let status = child.wait().map_err(|e| format!("wait: {e}"))?;
        if status.code().is_some() {
            return Err(format!("the exit status was lost: {status}"));
        }
    }
    Ok(())
}

pub(super) fn test_var25_a_fork_bomb_is_stopped() -> Result<(), String> {
    let before = free_memory();
    for _ in 0..2 {
        let status = spawn_helper(&["sec-var25-bomb"])?.wait().map_err(|e| format!("wait: {e}"))?;
        if !status.success() {
            return Err(format!("the bomb: {status}"));
        }
    }
    let lost = before.saturating_sub(free_memory());
    if lost > 32 << 20 {
        return Err(format!("{} MiB never came back", lost >> 20));
    }
    Ok(())
}

/// The kernel writes a few bytes in pages that a `fork` still shares: nothing around may change,
/// in the program or in its parent.
pub(super) fn test_var26_the_kernel_keeps_what_is_around_its_writes() -> Result<(), String> {
    const PAGE: usize = 4096;
    const FILL: u8 = 0xA5;
    let size = 4 * PAGE as u64;
    let base = unsafe { syscall6(SYS_MMAP, 0, size, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, u64::MAX, 0) };
    if base <= 0 {
        return Err(format!("mmap: {base}"));
    }
    // SAFETY: the pages were just mapped, for this function only.
    let pages = unsafe { std::slice::from_raw_parts_mut(base as *mut u8, size as usize) };
    pages.fill(FILL);
    let intact = |pages: &[u8], written: std::ops::Range<usize>| {
        pages.iter().enumerate().find(|(i, byte)| !written.contains(i) && **byte != FILL).map(|(i, _)| i)
    };
    std::fs::write("/tmp/var26", [7u8; 16]).map_err(|e| format!("write: {e}"))?;
    let file = std::fs::File::open("/tmp/var26").map_err(|e| format!("open: {e}"))?;

    let child = unsafe { syscall0(SYS_FORK) };
    if child == 0 {
        let at = PAGE + 1000;
        let read = unsafe { syscall3(SYS_READ, file.as_raw_fd() as u64, pages[at..].as_mut_ptr() as u64, 16) };
        let good = read == 16 && pages[at..at + 16] == [7; 16] && intact(pages, at..at + 16).is_none();
        unsafe { syscall1(SYS_EXIT, if good { 0 } else { 45 }) };
        unreachable!();
    }
    if child < 0 {
        return Err(format!("fork: {child}"));
    }
    let at = 2 * PAGE + 2000;
    let status = unsafe { syscall4(SYS_WAIT4, child as u64, pages[at..].as_mut_ptr() as u64, 0, 0) };
    let _ = std::fs::remove_file("/tmp/var26");
    if status != child || pages[at..at + 4] != [0; 4] {
        return Err(format!("wait4: {status}, child ended with {:?}", &pages[at..at + 4]));
    }
    let lost = intact(pages, at..at + 4);
    unsafe { syscall2(SYS_MUNMAP, base as u64, size) };
    lost.map_or(Ok(()), |i| Err(format!("byte {i} of the parent was lost")))
}

/// A signal comes while a function uses the 128 bytes below its stack pointer.
pub(super) fn test_var27_a_signal_keeps_the_red_zone() -> Result<(), String> {
    static HITS: AtomicUsize = AtomicUsize::new(0);
    extern "C" fn count(_signal: i32) {
        HITS.fetch_add(1, Ordering::SeqCst);
    }
    let action = KernelSigAction {
        sa_handler: count as *const () as usize as u64,
        sa_flags: SA_RESTORER,
        sa_restorer: crate::sigreturn_trampoline as *const () as usize as u64,
        sa_mask: 0,
    };
    let rc = unsafe { syscall4(SYS_RT_SIGACTION, SIGUSR1, &action as *const _ as u64, 0, 8) };
    if rc != 0 {
        return Err(format!("rt_sigaction: {rc}"));
    }
    let pid = unsafe { syscall0(SYS_GETPID) } as u64;
    for turn in 1..=20u64 {
        let key = turn.wrapping_mul(0x0101_0101_0101_0101);
        let damaged: u64;
        // SAFETY: only writes below the stack pointer, where nothing else lives here. `kill` sends
        // the signal to this very thread, so that it is there when the call returns.
        unsafe {
            std::arch::asm!(
                "mov r8, 16",
                "2: neg r8",
                "mov [rsp + r8 * 8], {key}",
                "neg r8",
                "dec r8",
                "jnz 2b",
                "syscall",
                "xor {damaged:e}, {damaged:e}",
                "mov r8, 16",
                "3: neg r8",
                "cmp [rsp + r8 * 8], {key}",
                "je 4f",
                "inc {damaged}",
                "4: neg r8",
                "dec r8",
                "jnz 3b",
                key = in(reg) key,
                damaged = out(reg) damaged,
                inout("rax") SYS_KILL => _,
                in("rdi") pid,
                in("rsi") SIGUSR1,
                out("rcx") _,
                out("r11") _,
                out("r8") _,
            );
        }
        if damaged != 0 {
            return Err(format!("turn {turn}: {damaged} of 16 words lost"));
        }
    }
    match HITS.load(Ordering::SeqCst) {
        0 => Err("no signal arrived".into()),
        _ => Ok(()),
    }
}
