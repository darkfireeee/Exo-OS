//! `madvise`: what a program gives back really goes, comes back as zeros, and nobody else loses anything. What the
//! kernel does not do, it refuses: a program that believes it is worse off than without an answer.

use crate::cores::{call, child, wait, Shared};
use crate::raw::*;
use exo_abi::errno::ENOMEM;
use exo_abi::numbers::{SYS_MADVISE, SYS_MREMAP};
use std::fs::File;
use std::io::Read;
use std::os::fd::AsRawFd;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

type Answer = Result<(), String>;

const PAGE: u64 = 4096;
const MIB: u64 = 1 << 20;
const DONTNEED: u64 = 4;
const READ_WRITE: u64 = PROT_READ | PROT_WRITE;
const SIGSEGV: i64 = 11;

fn text(e: std::io::Error) -> String {
    e.to_string()
}

fn map(size: u64, rights: u64, flags: u64, fd: u64) -> Result<u64, String> {
    // SAFETY: new memory, wherever there is room.
    let got = unsafe { syscall6(SYS_MMAP, 0, size, rights, flags, fd, 0) };
    if got > 0 { Ok(got as u64) } else { Err(format!("mmap of {size}: {got}")) }
}

fn pages(count: u64) -> Result<u64, String> {
    map(count * PAGE, READ_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, u64::MAX)
}

fn advise(at: u64, size: u64, advice: u64) -> i64 {
    call(SYS_MADVISE, at, size, advice)
}

fn word(at: u64) -> &'static AtomicU64 {
    // SAFETY: the callers only give words of pages that they have mapped, and that stay there meanwhile.
    unsafe { &*(at as *const AtomicU64) }
}

fn get(at: u64) -> u64 {
    word(at).load(Ordering::Relaxed)
}

fn expect(what: &str, got: i64, expected: i64) -> Answer {
    if got == expected { Ok(()) } else { Err(format!("{what}: {got} instead of {expected}")) }
}

/// Free memory of the machine, in bytes.
fn free_memory() -> Result<u64, String> {
    let mut info = [0u64; 16];
    // SAFETY: larger than a `sysinfo`.
    expect("sysinfo", unsafe { syscall1(SYS_SYSINFO, info.as_mut_ptr() as u64) }, 0)?;
    // `freeram`, after `uptime`, three loads and `totalram`, and `mem_unit`.
    Ok(info[5] * u64::from(info[13] as u32))
}

/// Waits for the pages of programs that have just ended.
fn memory_is_back(before: u64, margin: u64) -> Answer {
    let mut now = 0;
    for _ in 0..100 {
        now = free_memory()?;
        if now + margin >= before {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    Err(format!("{} KiB are missing", (before - now) / 1024))
}

/// The pages in the middle are empty, those around have not changed, and they can be used again.
fn only_what_was_given_back() -> Answer {
    let at = pages(64)?;
    for turn in 1..4u64 {
        (0..64).for_each(|page| word(at + page * PAGE + 8 * page).store(turn * 1000 + page, Ordering::Relaxed));
        // Not a whole number of pages: rounded up.
        expect("madvise", advise(at + 16 * PAGE, 31 * PAGE + 1, DONTNEED), 0)?;
        for page in 0..64 {
            let expected = if (16..48).contains(&page) { 0 } else { turn * 1000 + page };
            let got = get(at + page * PAGE + 8 * page);
            if got != expected {
                return Err(format!("turn {turn}, page {page}: {got} instead of {expected}"));
            }
        }
    }
    call(SYS_MUNMAP, at, 64 * PAGE, 0);
    Ok(())
}

/// The machine has the memory again at once, and as much of it after several times.
fn the_machine_gets_it_back() -> Answer {
    const SIZE: u64 = 64 * MIB;
    let before = free_memory()?;
    let at = pages(SIZE / PAGE)?;
    let fill = || (0..SIZE / PAGE).for_each(|page| word(at + page * PAGE).store(7, Ordering::Relaxed));
    fill();
    let full = free_memory()?;
    expect("madvise", advise(at, SIZE, DONTNEED), 0)?;
    let after = free_memory()?;
    if full + SIZE > before + 4 * MIB || after < full + SIZE - 4 * MIB {
        return Err(format!("free: {} MiB, {} once it is full, {} once it is given back", before / MIB, full / MIB, after / MIB));
    }
    let (mut filling, mut giving) = (Duration::ZERO, Duration::ZERO);
    for _ in 0..8 {
        let began = Instant::now();
        fill();
        filling += began.elapsed();
        expect("madvise", advise(at, SIZE, DONTNEED), 0)?;
        giving += began.elapsed();
    }
    let each = |time: Duration| time.as_nanos() / u128::from(8 * SIZE / PAGE);
    println!("VAR-45: a page: {} ns to use, {} ns to give back", each(filling), each(giving - filling));
    call(SYS_MUNMAP, at, SIZE, 0);
    memory_is_back(before, 4 * MIB)
}

/// Two threads use the pages that a third one gives back, and that it takes again elsewhere at once, as another
/// program does. A thread finds what it has written or zeros, and the new owner only what is its own.
fn while_others_use_it() -> Answer {
    const PAGES: u64 = 16;
    const MINE: u64 = 0xA11C_0000_0000_0000;
    const THEIRS: u64 = 0x0E44_1E55_0E44_1E55;
    let is_over = Shared::new()?;
    let taker = child(|| {
        while is_over.word(0).load(Ordering::Relaxed) == 0 {
            let Ok(at) = pages(PAGES) else { return 1 };
            let words = || (0..PAGES * PAGE / 64).map(|i| word(at + 64 * i));
            words().for_each(|word| word.store(THEIRS, Ordering::Relaxed));
            if words().any(|word| word.load(Ordering::Relaxed) != THEIRS) {
                return 2;
            }
            call(SYS_MUNMAP, at, PAGES * PAGE, 0);
        }
        0
    })?;
    let (at, others) = (pages(PAGES)?, pages(PAGES)?);
    let (stop, wrong, turns) = (AtomicBool::new(false), AtomicU64::new(0), AtomicU64::new(0));
    std::thread::scope(|scope| {
        for who in 0..2u64 {
            let (stop, wrong) = (&stop, &wrong);
            scope.spawn(move || {
                let mut count = 0;
                while !stop.load(Ordering::Relaxed) {
                    // One of the words that the others look at in their pages.
                    let place = at + count % PAGES * PAGE + 256 * who;
                    let found = get(place);
                    if found != 0 && found >> 8 != (MINE + count % PAGES) >> 8 {
                        wrong.store(found, Ordering::Relaxed);
                    }
                    word(place).store(MINE + count % PAGES, Ordering::Relaxed);
                    // The kernel writes there too, by its own way. The other thread never calls it: only the kernel can
                    // make its processor forget where the pages were.
                    if who == 1 {
                        // SAFETY: a piece of these pages that no other thread uses.
                        unsafe { syscall3(SYS_GETRANDOM, at + count % PAGES * PAGE + 2048, 1000, 0) };
                    }
                    count += 1;
                }
            });
        }
        let began = Instant::now();
        while began.elapsed() < Duration::from_millis(1500) {
            // What goes from one side comes to the other.
            let words = || (0..PAGES * PAGE / 64).map(|i| word(others + 64 * i));
            if advise(at, PAGES * PAGE, DONTNEED) != 0 {
                wrong.store(1, Ordering::Relaxed);
            }
            words().for_each(|word| word.store(THEIRS, Ordering::Relaxed));
            if let Some(found) = words().map(|word| word.load(Ordering::Relaxed)).find(|&found| found != THEIRS) {
                wrong.store(found, Ordering::Relaxed);
            }
            if advise(others, PAGES * PAGE, DONTNEED) != 0 {
                wrong.store(2, Ordering::Relaxed);
            }
            turns.fetch_add(1, Ordering::Relaxed);
        }
        stop.store(true, Ordering::Relaxed);
    });
    is_over.word(0).store(1, Ordering::Relaxed);
    expect("a program that only used its own pages", wait(taker), 0)?;
    call(SYS_MUNMAP, at, PAGES * PAGE, 0);
    call(SYS_MUNMAP, others, PAGES * PAGE, 0);
    match (wrong.into_inner(), turns.into_inner()) {
        (0, turns) if turns > 20 => Ok(()),
        (0, turns) => Err(format!("only {turns} turns")),
        (found, _) => Err(format!("found {found:#x}")),
    }
}

/// After a `fork`, each one gives back its own side only.
fn after_a_fork() -> Answer {
    let before = free_memory()?;
    for turn in 0..20 {
        let at = pages(32)?;
        let all = |value: u64| (0..32).all(|page| get(at + page * PAGE) == value);
        (0..32).for_each(|page| word(at + page * PAGE).store(5, Ordering::Relaxed));
        let go = Shared::new()?;
        let pid = child(|| {
            if turn % 2 == 0 {
                // The child gives back first.
                let is_right = advise(at, 32 * PAGE, DONTNEED) == 0 && all(0);
                go.word(0).store(1, Ordering::Relaxed);
                return if is_right { 0 } else { 1 };
            }
            while go.word(0).load(Ordering::Relaxed) == 0 {
                std::thread::yield_now();
            }
            if all(5) { 0 } else { 2 }
        })?;
        if turn % 2 == 1 {
            expect("madvise", advise(at, 32 * PAGE, DONTNEED), 0)?;
            go.word(0).store(1, Ordering::Relaxed);
        }
        expect("the other side", wait(pid), 0)?;
        if !all(if turn % 2 == 0 { 5 } else { 0 }) {
            return Err(format!("turn {turn}: this side has changed"));
        }
        call(SYS_MUNMAP, at, 32 * PAGE, 0);
    }
    memory_is_back(before, MIB)
}

/// A file never becomes zeros.
fn files_stay_files() -> Answer {
    let path = "/tmp/var45-file";
    let content: Vec<u8> = (0..3 * PAGE as usize).map(|i| (i % 251) as u8 + 1).collect();
    std::fs::write(path, &content).map_err(text)?;
    let file = File::options().read(true).write(true).open(path).map_err(text)?;
    let fd = file.as_raw_fd() as u64;
    // SAFETY: mapped just before, for as many bytes.
    let is_same = |at: u64| unsafe { std::slice::from_raw_parts(at as *const u8, content.len()) } == content;
    let read_only = map(3 * PAGE, PROT_READ, MAP_PRIVATE, fd)?;
    expect("a private file", advise(read_only, 3 * PAGE, DONTNEED), 0)?;
    let private = map(3 * PAGE, READ_WRITE, MAP_PRIVATE, fd)?;
    let answer = advise(private, 3 * PAGE, DONTNEED);
    let shared = map(3 * PAGE, READ_WRITE, MAP_SHARED, fd)?;
    expect("a shared file", advise(shared, 3 * PAGE, DONTNEED), 0)?;
    for (what, at) in [("read-only", read_only), ("private", private), ("shared", shared)] {
        if !is_same(at) {
            return Err(format!("{what}: the content is gone (answer {answer})"));
        }
    }
    // What has been written there would have to go: refused, or done.
    word(private).store(9, Ordering::Relaxed);
    if advise(private, 3 * PAGE, DONTNEED) == 0 && !is_same(private) {
        return Err("a private file: the answer is yes, and nothing has changed".into());
    }
    expect("mprotect", call(SYS_MPROTECT, private, 3 * PAGE, PROT_READ), 0)?;
    if advise(private, 3 * PAGE, DONTNEED) == 0 && !is_same(private) {
        return Err("a private file that is closed now: the answer is yes, and nothing has changed".into());
    }
    // It moves, and its pages stay those of a file.
    // SAFETY: the old place is not used any more.
    let moved = unsafe { syscall5(SYS_MREMAP, read_only, 3 * PAGE, 9 * PAGE, 1, 0) };
    if moved <= 0 {
        return Err(format!("mremap: {moved}"));
    }
    advise(moved as u64, 3 * PAGE, DONTNEED);
    if !is_same(moved as u64) {
        return Err("moved: the content is gone".into());
    }
    let mut now = Vec::new();
    File::open(path).and_then(|mut file| file.read_to_end(&mut now)).map_err(text)?;
    if now != content {
        return Err("the file itself has changed".into());
    }
    for (at, count) in [(moved as u64, 9), (private, 3), (shared, 3)] {
        call(SYS_MUNMAP, at, count * PAGE, 0);
    }
    std::fs::remove_file(path).map_err(text)
}

#[repr(C, align(4096))]
struct Pages<const WORDS: usize>([AtomicU64; WORDS]);

static EMPTY: Pages<8192> = Pages([const { AtomicU64::new(0) }; 8192]);
static FULL: Pages<1024> = Pages([const { AtomicU64::new(0x1234_5678) }; 1024]);

/// The memory that comes with the program: `.bss` and `.data`.
fn the_memory_of_the_program_itself() -> Answer {
    for memory in [(&EMPTY.0[..], 0), (&FULL.0[..], 0x1234_5678)] {
        let (words, first) = memory;
        words.iter().for_each(|word| word.store(77, Ordering::Relaxed));
        expect("madvise", advise(words.as_ptr() as u64, size_of_val(words) as u64, DONTNEED), 0)?;
        if let Some(found) = words.iter().map(|word| word.load(Ordering::Relaxed)).find(|&found| found != first) {
            return Err(format!("{found:#x} instead of {first:#x}"));
        }
    }
    Ok(())
}

/// A program that throws a part of itself away, and ends: nothing is lost for the machine.
fn a_program_without_its_memory() -> Answer {
    let before = free_memory()?;
    for _ in 0..60 {
        let pid = child(|| {
            EMPTY.0.iter().for_each(|word| word.store(1, Ordering::Relaxed));
            call(SYS_MUNMAP, EMPTY.0.as_ptr() as u64, size_of_val(&EMPTY.0) as u64, 0) as i32
        })?;
        expect("its status", wait(pid), 0)?;
    }
    memory_is_back(before, 512 * 1024)
}

/// Holes, wrong addresses, and what this kernel does not do.
fn what_is_refused() -> Answer {
    let at = pages(8)?;
    let fill = || [0u64, 1, 2, 5, 6, 7].iter().for_each(|page| word(at + page * PAGE).store(3, Ordering::Relaxed));
    call(SYS_MUNMAP, at + 3 * PAGE, 2 * PAGE, 0);
    fill();
    expect("over a hole", advise(at + PAGE, 5 * PAGE, DONTNEED), ENOMEM)?;
    let found = [0u64, 1, 2, 5, 6, 7].map(|page| get(at + page * PAGE));
    if found != [3, 0, 0, 0, 3, 3] {
        return Err(format!("over a hole: {found:?}"));
    }
    expect("a hint over a hole", advise(at, 8 * PAGE, 1), ENOMEM)?;
    expect("nothing", advise(at + 3 * PAGE, 0, DONTNEED), 0)?;
    for (what, place, size, expected) in [
        ("not a page", at + 1, PAGE, EINVAL),
        ("too long", at, u64::MAX, EINVAL),
        ("around the end", at, u64::MAX - at - PAGE, ENOMEM),
        ("the kernel", 0xFFFF_8000_0000_0000, PAGE, ENOMEM),
        ("half of the addresses", 0x8000_0000_0000 - PAGE, 2 * PAGE, ENOMEM),
        ("no address", 0x0123_4567_89AB_C000, PAGE, ENOMEM),
    ] {
        for advice in [DONTNEED, 0] {
            expect(what, advise(place, size, advice), expected)?;
        }
    }
    // Hints. Doing nothing is right.
    for advice in [0, 1, 2, 3, 8, 14, 15, 16, 17, 20, 21] {
        expect("a hint", advise(at, PAGE, advice), 0)?;
    }
    // Unknown ones, and promises: keys wiped after a `fork`, pages kept from a child, guards, pages made now.
    for advice in [u64::MAX, 5, 7, 9, 10, 18, 22, 23, 25, 100, 101, 102, 103, 12345] {
        expect(&format!("advice {advice}"), advise(at, PAGE, advice), EINVAL)?;
    }
    // Pages without rights go too, and stay without rights.
    fill();
    expect("mprotect", call(SYS_MPROTECT, at, PAGE, PROT_NONE), 0)?;
    expect("without rights", advise(at, PAGE, DONTNEED), 0)?;
    let touched = child(|| get(at) as i32)?;
    let status = wait(touched) & 0x7F;
    expect("a touch without rights", status, SIGSEGV)?;
    expect("mprotect", call(SYS_MPROTECT, at, PAGE, READ_WRITE), 0)?;
    if get(at) != 0 {
        return Err(format!("without rights: {} is still there", get(at)));
    }
    call(SYS_MUNMAP, at, 8 * PAGE, 0);
    Ok(())
}

/// Large programs reserve far more than they use. The machine must not stop to look at each page.
fn a_huge_reservation() -> Answer {
    const SIZE: u64 = 1 << 39;
    let mut slow = Vec::new();
    let mut timed = |what: &str, answer: &mut dyn FnMut() -> i64| -> Answer {
        let began = Instant::now();
        expect(what, answer(), 0)?;
        if began.elapsed() > Duration::from_millis(500) {
            slow.push(format!("{what} takes {:?}", began.elapsed()));
        }
        Ok(())
    };
    let at = map(SIZE, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS, u64::MAX)?;
    let used = at + SIZE / 2 + 5 * PAGE;
    timed("mprotect", &mut || call(SYS_MPROTECT, used, 3 * PAGE, READ_WRITE))?;
    (0..3).for_each(|page| word(used + page * PAGE).store(1, Ordering::Relaxed));
    timed("madvise", &mut || advise(at, SIZE, DONTNEED))?;
    timed("mprotect of it all", &mut || call(SYS_MPROTECT, at, SIZE, PROT_READ))?;
    timed("mprotect to nothing", &mut || call(SYS_MPROTECT, at, SIZE, PROT_NONE))?;
    timed("mprotect back", &mut || call(SYS_MPROTECT, used, 3 * PAGE, READ_WRITE))?;
    let is_forgotten = (0..3).any(|page| get(used + page * PAGE) != 0);
    timed("munmap", &mut || call(SYS_MUNMAP, at, SIZE, 0))?;
    if is_forgotten {
        slow.push("a page in the middle was forgotten".into());
    }
    if slow.is_empty() { Ok(()) } else { Err(slow.join(", ")) }
}

pub fn run() -> Result<(), String> {
    let tests: [(&str, fn() -> Answer); 9] = [
        ("only what was given back", only_what_was_given_back),
        ("the machine gets it back", the_machine_gets_it_back),
        ("while others use it", while_others_use_it),
        ("after a fork", after_a_fork),
        ("files stay files", files_stay_files),
        ("the memory of the program itself", the_memory_of_the_program_itself),
        ("a program without its memory", a_program_without_its_memory),
        ("what is refused", what_is_refused),
        ("a huge reservation", a_huge_reservation),
    ];
    let mut failed = Vec::new();
    for (name, test) in tests {
        let began = Instant::now();
        match test() {
            Ok(()) => println!("VAR-45: {name} ({:?})", began.elapsed()),
            Err(error) => failed.push(format!("{name}: {error}")),
        }
    }
    if failed.is_empty() { Ok(()) } else { Err(failed.join("; ")) }
}
