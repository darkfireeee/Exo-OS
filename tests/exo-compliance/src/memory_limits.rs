//! VAR-52: memory. One call that asks for all of it, areas that move, shrink and come back, words shared after a `fork`:
//! nobody loses what they wrote, and nobody takes what the others need.

use crate::cores::{call, child, wait, Shared, SIGKILL};
use crate::lives::run_parts;
use crate::raw::*;
use exo_abi::numbers::*;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::time::{Duration, Instant};

type Answer = Result<(), String>;
const PAGE: u64 = 4096;
const MREMAP_MAYMOVE: u64 = 1;

/// The memory of the machine and what is free of it, in bytes.
fn sizes() -> (u64, u64) {
    let mut info = [0u64; 16];
    call(SYS_SYSINFO, info.as_mut_ptr() as u64, 0, 0);
    // `mem_unit`: the system counts in pages.
    let unit = info[13] & 0xFFFF_FFFF;
    (info[4] * unit, info[5] * unit)
}

fn map(length: u64, flags: u64, file: u64) -> i64 {
    // SAFETY: a new mapping, that nothing else uses.
    unsafe { syscall6(SYS_MMAP, 0, length, PROT_READ | PROT_WRITE, flags, file, 0) }
}

fn in_a_child(what: &str, work: impl FnOnce() -> i32) -> Answer {
    match wait(child(work)?) {
        0 => Ok(()),
        status => Err(format!("{what}: status {status:#x}")),
    }
}

/// What the others still can do while somebody holds everything.
fn others_live() -> Answer {
    for _ in 0..20 {
        in_a_child("a small program beside", || {
            let page = map(64 * PAGE, MAP_PRIVATE | MAP_ANONYMOUS, u64::MAX);
            if page < 0 {
                return 1;
            }
            for i in 0..64 {
                // SAFETY: inside the mapping.
                unsafe { ((page as u64 + i * PAGE) as *mut u64).write_volatile(i) };
            }
            0
        })?;
    }
    Ok(())
}

/// One call, one byte of file, all the memory of the machine.
fn a_shared_file_larger_than_the_machine() -> Answer {
    let (total, _) = sizes();
    let shared = Shared::new()?;
    let greedy = child(|| {
        let file = call(SYS_MEMFD_CREATE, c"all".as_ptr() as u64, 0, 0);
        call(SYS_FTRUNCATE, file as u64, 1, 0);
        let mut got = 0;
        for size in [total, total / 2, total / 4, total / 8, total / 8, total / 16] {
            got += i32::from(map(size & !(PAGE - 1), MAP_SHARED, file as u64) > 0);
        }
        shared.word(0).store(1 + got as u64, Ordering::Release);
        std::thread::sleep(Duration::from_secs(4));
        0
    })?;
    let limit = Instant::now() + Duration::from_secs(60);
    while shared.word(0).load(Ordering::Acquire) == 0 && Instant::now() < limit {
        std::thread::sleep(Duration::from_millis(10));
        if call(SYS_KILL, greedy, 0, 0) != 0 {
            break;
        }
    }
    let answer = others_live();
    let (_, free) = sizes();
    call(SYS_KILL, greedy, SIGKILL, 0);
    wait(greedy);
    answer?;
    if free < total / 64 { Err(format!("a mapping of a file of one byte leaves {} KiB", free >> 10)) } else { Ok(()) }
}

/// The same with shared memory that has no file, page after page: its owner ends, the others do not.
fn shared_memory_until_the_end() -> Answer {
    let (total, _) = sizes();
    let greedy = child(|| {
        for _ in 0..64 {
            let at = map(total / 16 & !(PAGE - 1), MAP_SHARED | MAP_ANONYMOUS, u64::MAX);
            if at < 0 {
                return 0;
            }
            for page in 0..(total / 16 / PAGE) {
                // SAFETY: inside the mapping.
                unsafe { ((at as u64 + page * PAGE) as *mut u64).write_volatile(page) };
            }
        }
        1
    })?;
    others_live()?;
    let status = wait(greedy);
    others_live()?;
    // It is stopped, or the kernel had said no.
    if status == 0 || status & 0x7f != 0 { Ok(()) } else { Err(format!("shared memory without end: status {status:#x}")) }
}

/// Pages that are closed for a while keep what they hold, wherever they go.
fn closed_pages_move_with_their_content() -> Answer {
    in_a_child("mremap of closed pages", || {
        const PAGES: u64 = 16;
        let at = map(PAGES * PAGE, MAP_PRIVATE | MAP_ANONYMOUS, u64::MAX) as u64;
        // SAFETY: inside mappings of this function, all along.
        unsafe {
            for i in 0..PAGES {
                ((at + i * PAGE) as *mut u64).write_volatile(0xA11CE + i);
            }
            // Half of them closed, half of them open.
            if syscall3(SYS_MPROTECT, at + 8 * PAGE, 8 * PAGE, PROT_NONE) != 0 {
                return 1;
            }
            let half = syscall5(SYS_MREMAP, at + 8 * PAGE, 8 * PAGE, 64 * PAGE, MREMAP_MAYMOVE, 0);
            if half < 0 {
                // A refusal loses nothing.
                return i32::from(syscall3(SYS_MPROTECT, at + 8 * PAGE, 8 * PAGE, PROT_READ) != 0 || ((at + 8 * PAGE) as *const u64).read_volatile() != 0xA11CE + 8) * 2;
            }
            if syscall3(SYS_MPROTECT, half as u64, 64 * PAGE, PROT_READ | PROT_WRITE) != 0 {
                return 3;
            }
            for i in 0..8 {
                if ((half as u64 + i * PAGE) as *const u64).read_volatile() != 0xA11CE + 8 + i {
                    return 4;
                }
            }
            // The place that they left is free: whoever comes there can use it.
            let again = syscall6(SYS_MMAP, at + 8 * PAGE, 8 * PAGE, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED, u64::MAX, 0);
            if again as u64 != at + 8 * PAGE {
                return 5;
            }
            for i in 8..16 {
                let word = (at + i * PAGE) as *mut u64;
                if word.read_volatile() != 0 {
                    return 6;
                }
                word.write_volatile(1);
            }
        }
        0
    })
}

/// What a program gives back with `brk` is given back, and is zero when it comes again.
fn a_heap_that_shrinks() -> Answer {
    in_a_child("brk", || {
        const SIZE: u64 = 64 << 20;
        let start = (call(SYS_BRK, 0, 0, 0) as u64 + PAGE - 1) & !(PAGE - 1);
        let (_, before) = sizes();
        for round in 0..3 {
            if call(SYS_BRK, start + SIZE, 0, 0) as u64 != start + SIZE {
                return 1;
            }
            for page in 0..SIZE / PAGE {
                let word = (start + page * PAGE) as *mut u64;
                // SAFETY: inside the heap, that was just made larger.
                unsafe {
                    if word.read_volatile() != 0 {
                        println!("VAR-52: brk, round {round}: old content in page {page}");
                        return 2;
                    }
                    word.write_volatile(page + 1);
                }
            }
            if call(SYS_BRK, start, 0, 0) as u64 != start {
                return 3;
            }
        }
        std::thread::sleep(Duration::from_millis(200));
        let (_, after) = sizes();
        if before.saturating_sub(after) > SIZE / 2 {
            println!("VAR-52: brk keeps {} KiB", (before - after) >> 10);
            return 4;
        }
        0
    })
}

/// A word that a `fork` has made private: its threads still find each other.
fn a_word_after_a_fork() -> Answer {
    in_a_child("futex after a fork", || {
        const FUTEX_WAIT: u64 = 0;
        const FUTEX_WAKE: u64 = 1;
        static WORD: AtomicU32 = AtomicU32::new(0);
        static BACK: AtomicU64 = AtomicU64::new(0);
        WORD.store(0, Ordering::SeqCst);
        // The child keeps the page shared for copy on write.
        let Ok(keeper) = child(|| {
            std::thread::sleep(Duration::from_secs(4));
            0
        }) else { return 1 };
        let waiter = std::thread::spawn(|| {
            let limit = [3u64, 0];
            // SAFETY: the word is a static.
            let got = unsafe { syscall6(SYS_FUTEX, WORD.as_ptr() as u64, FUTEX_WAIT, 0, limit.as_ptr() as u64, 0, 0) };
            BACK.store(if got == 0 { 1 } else { 2 }, Ordering::SeqCst);
        });
        std::thread::sleep(Duration::from_millis(300));
        WORD.store(1, Ordering::SeqCst);
        // SAFETY: the word is a static.
        unsafe { syscall6(SYS_FUTEX, WORD.as_ptr() as u64, FUTEX_WAKE, 1, 0, 0, 0) };
        let _ = waiter.join();
        call(SYS_KILL, keeper, SIGKILL, 0);
        wait(keeper);
        i32::from(BACK.load(Ordering::SeqCst) != 1) * 2
    })
}

/// A file mapped further than its end: its pages come when they are touched, also those of a file that has grown
/// since, or that is too large to be taken at once. Past the end, the program may not touch.
fn a_file_that_grows_under_its_mapping() -> Answer {
    const SIZE: u64 = 32 << 20;
    let file = call(SYS_MEMFD_CREATE, c"grows".as_ptr() as u64, 0, 0) as u64;
    call(SYS_FTRUNCATE, file, PAGE, 0);
    let (one, two) = (map(SIZE, MAP_SHARED, file), map(SIZE, MAP_SHARED, file));
    if one < 0 || two < 0 {
        return Err(format!("mapping further than the end: {one}, {two}"));
    }
    let word = |at: i64, offset: u64| (at as u64 + offset) as *mut u64;
    let status = wait(child(|| {
        // SAFETY: inside the mapping; past the end of the file, which the kernel refuses.
        unsafe { word(one, 4 * PAGE).write_volatile(1) };
        0
    })?);
    if status == 0 {
        return Err("a page past the end of a file can be written".into());
    }
    call(SYS_FTRUNCATE, file, SIZE, 0);
    in_a_child("the new pages", || {
        // SAFETY: inside both mappings, and now inside the file.
        unsafe {
            for offset in [0, 4 * PAGE, SIZE / 2 + PAGE, SIZE - PAGE] {
                word(one, offset).write_volatile(offset + 7);
                if word(two, offset).read_volatile() != offset + 7 {
                    return 1;
                }
            }
        }
        0
    })?;
    // SAFETY: the mappings are still there; the child has ended.
    let seen = unsafe { word(two, SIZE - PAGE).read_volatile() };
    let large = map(SIZE, MAP_SHARED, file);
    // SAFETY: a mapping of the whole file: its last page is not one of those taken at once.
    let again = if large < 0 { 0 } else { unsafe { word(large, SIZE - PAGE).read_volatile() } };
    for at in [one, two, large] {
        call(SYS_MUNMAP, at as u64, SIZE, 0);
    }
    call(SYS_CLOSE, file, 0, 0);
    if seen == SIZE - PAGE + 7 && again == seen { Ok(()) } else { Err(format!("a page that came late: {seen:#x}, {again:#x}")) }
}

const PARTS: &[(&str, fn() -> Answer)] = &[
    ("file", a_shared_file_larger_than_the_machine),
    ("shared", shared_memory_until_the_end),
    ("closed", closed_pages_move_with_their_content),
    ("heap", a_heap_that_shrinks),
    ("word", a_word_after_a_fork),
    ("grows", a_file_that_grows_under_its_mapping),
];

pub fn run() -> Answer {
    run_parts(PARTS, "var52-parts")
}
