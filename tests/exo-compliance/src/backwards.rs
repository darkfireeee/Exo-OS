//! VAR-57: a program that has told the processor to copy backwards (`std`). The kernel that it enters must copy forwards all
//! the same: a page that it cleans the wrong way round keeps what somebody else had there, and the page before it is lost.

use crate::cores::{child, wait};
use crate::raw::*;
use exo_abi::numbers::{SYS_MMAP, SYS_MUNMAP, SYS_SETITIMER};
use std::fs;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

type Answer = Result<(), String>;

const PAGE: u64 = 4096;
const BACKWARDS: u64 = 1 << 10;
const SIGALRM: u64 = 14;

fn new_pages(count: u64) -> Result<*mut u8, String> {
    // SAFETY: new pages, wherever the kernel wants them.
    let at = unsafe { syscall6(SYS_MMAP, 0, count * PAGE, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, u64::MAX, 0) };
    if at < 0 { Err(format!("mmap: {at}")) } else { Ok(at as *mut u8) }
}

fn give_back(pages: *mut u8, count: u64) -> Answer {
    // SAFETY: those of `new_pages`, that nobody uses any more.
    match unsafe { syscall6(SYS_MUNMAP, pages as u64, count * PAGE, 0, 0, 0, 0) } {
        0 => Ok(()),
        error => Err(format!("munmap: {error}")),
    }
}

/// Memory that others have used comes back clean, even to a program that asks for it backwards.
fn new_memory_is_clean() -> Answer {
    const COUNT: u64 = 2048;
    let left = child(|| {
        let Ok(pages) = new_pages(COUNT) else { return 1 };
        // SAFETY: as many bytes as there are.
        unsafe { pages.write_bytes(0xA5, (COUNT * PAGE) as usize) };
        0
    })?;
    if wait(left) != 0 {
        return Err("the program that leaves its memory".into());
    }
    let pages = new_pages(COUNT)?;
    for page in 0..COUNT {
        // SAFETY: inside of `pages`. The direction is put back before anybody else runs.
        unsafe {
            let at = pages.add((page * PAGE) as usize);
            std::arch::asm!("std", "mov byte ptr [{at}], 1", "cld", at = in(reg) at);
            let words = std::slice::from_raw_parts(at.cast::<u64>(), PAGE as usize / 8);
            if let Some(word) = (0..words.len()).find(|&word| words[word] != u64::from(word == 0)) {
                return Err(format!("page {page} has {:#x} in its word {word}", words[word]));
            }
        }
    }
    give_back(pages, COUNT)
}

/// The kernel works while a program runs backwards: the clock, and other programs.
fn others_go_on() -> Answer {
    let ends = Instant::now() + Duration::from_millis(600);
    let backwards: Vec<u64> = (0..4)
        .map(|_| {
            child(move || {
                while Instant::now() < ends {
                    let flags: u64;
                    // SAFETY: counts, then puts the direction back.
                    unsafe {
                        std::arch::asm!("std", "2:", "dec {n}", "jnz 2b", "pushfq", "pop {flags}", "cld", n = inout(reg) 2_000_000u64 => _, flags = out(reg) flags);
                    }
                    if flags & BACKWARDS == 0 {
                        return 1;
                    }
                }
                0
            })
        })
        .collect::<Result<_, _>>()?;
    let name = "/tmp/backwards";
    let mut turn = 0u8;
    while Instant::now() < ends {
        turn = turn.wrapping_add(1);
        let bytes = vec![turn; 30_000];
        fs::write(name, &bytes).map_err(|error| error.to_string())?;
        if fs::read(name).map_err(|error| error.to_string())? != bytes {
            return Err("a file that changes".into());
        }
    }
    fs::remove_file(name).map_err(|error| error.to_string())?;
    let ends: Vec<i64> = backwards.into_iter().map(wait).filter(|&status| status != 0).collect();
    if ends.is_empty() { Ok(()) } else { Err(format!("the programs: {ends:x?}")) }
}

/// 1 plus the flags that the handler has found.
static FOUND: AtomicU64 = AtomicU64::new(0);

extern "C" fn note_flags(_signal: i32) {
    let flags: u64;
    // SAFETY: only reads the flags. Before anything else: the compiler takes the direction for granted.
    unsafe { std::arch::asm!("pushfq", "pop {}", "cld", out(reg) flags) };
    FOUND.store(flags + 1, Ordering::SeqCst);
}

/// A handler is a function like any other, that counts on its direction. What it has interrupted finds its own again.
fn handlers_go_forwards() -> Answer {
    let restorer = sigreturn_trampoline as *const () as u64;
    let action = KernelSigAction { sa_handler: note_flags as *const () as u64, sa_flags: SA_RESTORER, sa_restorer: restorer, sa_mask: 0 };
    // Interval, then first time: seconds and microseconds.
    let once = [0u64, 0, 0, 20_000];
    // SAFETY: both are complete, and live during the calls.
    let ready = unsafe { (syscall4(SYS_RT_SIGACTION, SIGALRM, &raw const action as u64, 0, 8), syscall3(SYS_SETITIMER, 0, once.as_ptr() as u64, 0)) };
    if ready != (0, 0) {
        return Err(format!("rt_sigaction, setitimer: {ready:?}"));
    }
    let ends = Instant::now() + Duration::from_secs(5);
    while FOUND.load(Ordering::SeqCst) == 0 && Instant::now() < ends {
        let flags: u64;
        // SAFETY: counts, then puts the direction back.
        unsafe {
            std::arch::asm!("std", "2:", "dec {n}", "jnz 2b", "pushfq", "pop {flags}", "cld", n = inout(reg) 3_000_000u64 => _, flags = out(reg) flags);
        }
        if flags & BACKWARDS == 0 {
            return Err("the direction of the program is lost".into());
        }
    }
    match FOUND.load(Ordering::SeqCst) {
        0 => Err("no signal".into()),
        found if (found - 1) & BACKWARDS != 0 => Err("a handler starts backwards".into()),
        _ => Ok(()),
    }
}

pub fn run() -> Answer {
    let tests: [(&str, fn() -> Answer); 3] =
        [("new memory is clean", new_memory_is_clean), ("others go on", others_go_on), ("handlers go forwards", handlers_go_forwards)];
    for (name, test) in tests {
        test().map_err(|error| format!("{name}: {error}"))?;
        println!("VAR-57: {name}");
    }
    Ok(())
}
