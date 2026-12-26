//! What several processors do at the same time in the kernel, each one trying to disturb the others: new pages, copies
//! after a `fork`, files, pipes and sockets.

use crate::cores::{call, child, wait, Shared, SIGKILL};
use crate::raw::*;
use exo_abi::errno::EFAULT;
use exo_abi::numbers::*;
use std::fs::File;
use std::io::{Read, Seek, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::FileExt;
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Barrier;
use std::time::{Duration, Instant};

type Answer = Result<(), String>;

const PAGE: u64 = 4096;
const WORDS: u64 = PAGE / 8;

fn text(e: std::io::Error) -> String {
    e.to_string()
}

/// `count` new pages, at `at` if it is not 0.
fn pages(at: u64, count: u64, rights: u64) -> Result<u64, String> {
    let fixed = if at == 0 { 0 } else { MAP_FIXED };
    // SAFETY: `at` is only given for pages reserved by the same test.
    let got = unsafe { syscall6(SYS_MMAP, at, count * PAGE, rights, MAP_PRIVATE | MAP_ANONYMOUS | fixed, u64::MAX, 0) };
    if got > 0 { Ok(got as u64) } else { Err(format!("mmap: {got}")) }
}

fn word(at: u64) -> &'static AtomicU64 {
    // SAFETY: the callers only give words of pages that they have mapped, and that stay there meanwhile.
    unsafe { &*(at as *const AtomicU64) }
}

fn sum_of(statuses: impl Iterator<Item = i64>) -> Answer {
    let wrong: Vec<i64> = statuses.filter(|&status| status != 0).collect();
    if wrong.is_empty() { Ok(()) } else { Err(format!("children: {wrong:x?}")) }
}

/// Three threads touch the same new pages at the same time: each page is given once, or what the first one has written
/// there is lost. Every other time, the program has made a copy of itself since it asked for these pages.
fn the_same_new_pages() -> Answer {
    const THREADS: u64 = 3;
    const PAGES: u64 = 64;
    let start = Barrier::new(THREADS as usize);
    for round in 0..40 {
        let at = pages(0, PAGES, PROT_READ | PROT_WRITE)?;
        if round % 2 == 1 {
            // Some of them are there, and shared from now on.
            (0..PAGES).step_by(3).for_each(|page| word(at + page * PAGE + 128).store(1, Ordering::Relaxed));
            sum_of([wait(child(|| 0)?)].into_iter())?;
        }
        std::thread::scope(|scope| {
            for who in 0..THREADS {
                let start = &start;
                scope.spawn(move || {
                    start.wait();
                    for page in 0..PAGES {
                        word(at + page * PAGE + 8 * who).store(round + 1, Ordering::Relaxed);
                        word(at + page * PAGE + 64).fetch_add(1, Ordering::Relaxed);
                    }
                });
            }
        });
        for page in 0..PAGES {
            let seen = |i: u64| word(at + page * PAGE + 8 * i).load(Ordering::Relaxed);
            if seen(8) != THREADS || (0..THREADS).any(|who| seen(who) != round + 1) {
                return Err(format!("round {round}, page {page}: {} touches of {THREADS}", seen(8)));
            }
        }
        call(SYS_MUNMAP, at, PAGES * PAGE, 0);
    }
    Ok(())
}

/// Programs take pages, fill them and give them back without end. A page comes empty, and nobody else writes there.
fn pages_go_round() -> Answer {
    let work = |who: u64| -> i32 {
        let began = Instant::now();
        let mut round = 0u64;
        while began.elapsed() < Duration::from_millis(600) {
            round += 1;
            let count = 1 + (round * 7 + who) % 90;
            let Ok(at) = pages(0, count, PROT_READ | PROT_WRITE) else { return 1 };
            let own = who << 32 | round;
            for page in 0..count {
                let place = at + page * PAGE;
                if [0, 1, WORDS / 2, WORDS - 1].into_iter().any(|i| word(place + 8 * i).load(Ordering::Relaxed) != 0) {
                    return 2;
                }
                (0..WORDS).step_by(37).for_each(|i| word(place + 8 * i).store(own ^ page, Ordering::Relaxed));
            }
            for page in 0..count {
                if (0..WORDS).step_by(37).any(|i| word(at + page * PAGE + 8 * i).load(Ordering::Relaxed) != own ^ page) {
                    return 3;
                }
            }
            // Half at once, and the rest a page at a time.
            if round % 2 == 0 {
                call(SYS_MUNMAP, at, count * PAGE, 0);
            } else {
                (0..count).for_each(|page| { call(SYS_MUNMAP, at + page * PAGE, PAGE, 0); });
            }
        }
        0
    };
    let pids = (0..4).map(|who| child(|| work(who + 1))).collect::<Result<Vec<_>, _>>()?;
    sum_of(pids.into_iter().map(wait))
}

/// A program and its copies write to the pages that they share, at the same time: each one keeps its own.
fn copies_after_a_fork() -> Answer {
    const PAGES: u64 = 48;
    const COPIES: u64 = 3;
    let shared = Shared::new()?;
    let at = pages(0, PAGES, PROT_READ | PROT_WRITE)?;
    let fill = |tag: u64| (0..PAGES).for_each(|page| (0..WORDS).step_by(61).for_each(|i| word(at + page * PAGE + 8 * i).store(tag + page, Ordering::Relaxed)));
    let holds = |tag: u64| (0..PAGES).all(|page| (0..WORDS).step_by(61).all(|i| word(at + page * PAGE + 8 * i).load(Ordering::Relaxed) == tag + page));
    for round in 0..25u64 {
        let (before, start) = (round << 20, shared.word(round as usize));
        fill(before);
        let copy = |who: u64| -> i32 {
            while start.load(Ordering::Acquire) == 0 {
                std::hint::spin_loop();
            }
            if !holds(before) {
                return 1;
            }
            fill(who << 40);
            i32::from(!holds(who << 40)) * 2
        };
        let pids = (1..=COPIES).map(|who| child(|| copy(who))).collect::<Result<Vec<_>, _>>()?;
        start.store(1, Ordering::Release);
        fill(9 << 40);
        let kept = holds(9 << 40);
        sum_of(pids.into_iter().map(wait)).map_err(|e| format!("round {round}: {e}"))?;
        if !kept || !holds(9 << 40) {
            return Err(format!("round {round}: a copy has written in the memory of the first one"));
        }
    }
    call(SYS_MUNMAP, at, PAGES * PAGE, 0);
    Ok(())
}

/// Several programs add lines to one file. None is lost, cut or covered.
fn lines_of_several_programs() -> Answer {
    const WRITERS: u64 = 3;
    const LINES: u64 = 300;
    let path = "/tmp/var44-lines";
    File::create(path).map_err(text)?;
    let write = |who: u64| -> i32 {
        let Ok(mut file) = File::options().append(true).open(path) else { return 1 };
        for number in 0..LINES {
            // Of different lengths: they cross the pages of the cache.
            let line = format!("{who}:{number}:{}\n", "x".repeat((number * 13 % 60) as usize));
            if file.write_all(line.as_bytes()).is_err() {
                return 2;
            }
        }
        0
    };
    let pids = (0..WRITERS).map(|who| child(|| write(who))).collect::<Result<Vec<_>, _>>()?;
    sum_of(pids.into_iter().map(wait))?;
    let content = std::fs::read_to_string(path).map_err(text)?;
    std::fs::remove_file(path).map_err(text)?;
    let mut next = [0; WRITERS as usize];
    for line in content.lines() {
        let mut parts = line.split(':');
        let mut number = || parts.next()?.parse::<u64>().ok();
        let (Some(who), Some(number)) = (number(), number()) else { return Err(format!("a line is damaged: {line:?}")) };
        if next[who as usize] != number || parts.next().map(str::len) != Some((number * 13 % 60) as usize) {
            return Err(format!("line {number} of {who} instead of {}", next[who as usize]));
        }
        next[who as usize] += 1;
    }
    if next == [LINES; WRITERS as usize] { Ok(()) } else { Err(format!("lines: {next:?}")) }
}

/// Every way to change a file changes its date.
fn dates_of_changes() -> Answer {
    let path = "/tmp/var44-date";
    let mut file = File::create(path).map_err(text)?;
    file.write_all(b"first").map_err(text)?;
    let date = || std::fs::metadata(path).and_then(|metadata| metadata.modified()).map_err(text);
    type Change<'a> = &'a mut dyn FnMut() -> std::io::Result<()>;
    let mut other = File::options().append(true).open(path).map_err(text)?;
    let changes: [(&str, Change); 3] = [
        ("write", &mut || file.write_all(b"second")),
        ("append", &mut || other.write_all(b"third")),
        ("pwrite", &mut || file_at(path)?.write_all_at(b"x", 1)),
    ];
    for (name, change) in changes {
        let before = date()?;
        std::thread::sleep(Duration::from_millis(15));
        change().map_err(text)?;
        if date()? <= before {
            return Err(format!("{name} leaves the date as it was"));
        }
    }
    std::fs::remove_file(path).map_err(text)
}

fn file_at(path: &str) -> std::io::Result<File> {
    File::options().write(true).open(path)
}

/// Threads read the same opened file: each record goes to one of them. Another one reads a record that changes without
/// end: it is always whole.
fn a_file_read_by_several() -> Answer {
    const RECORDS: u64 = 600;
    const SIZE: usize = 512;
    let mut file = File::options().read(true).write(true).create(true).truncate(true).open("/tmp/var44-records").map_err(text)?;
    for number in 0..RECORDS {
        file.write_all(&[number.to_le_bytes(); SIZE / 8].concat()).map_err(text)?;
    }
    file.rewind().map_err(text)?;
    let changing = File::options().read(true).write(true).create(true).truncate(true).open("/tmp/var44-changing").map_err(text)?;
    let taken: Vec<AtomicU64> = (0..RECORDS).map(|_| AtomicU64::new(0)).collect();
    let (is_over, wrong) = (AtomicBool::new(false), AtomicU64::new(0));
    std::thread::scope(|scope| {
        let readers: Vec<_> = (0..3).map(|_| scope.spawn(|| {
            let mut record = [0u8; SIZE];
            while (&file).read(&mut record).is_ok_and(|size| size == SIZE) {
                let number = u64::from_le_bytes(record[..8].try_into().unwrap_or_default());
                let is_whole = record.chunks(8).all(|word| word == number.to_le_bytes());
                match taken.get(number as usize).filter(|_| is_whole) {
                    Some(count) => count.fetch_add(1, Ordering::Relaxed),
                    None => wrong.fetch_add(1, Ordering::Relaxed),
                };
            }
        })).collect();
        scope.spawn(|| {
            let mut turn = 0u8;
            while !is_over.load(Ordering::Relaxed) {
                turn = turn.wrapping_add(1);
                if changing.write_all_at(&[turn; 64], 100).is_err() {
                    wrong.fetch_add(1000, Ordering::Relaxed);
                }
            }
        });
        let look = scope.spawn(|| {
            let mut seen = [0u8; 64];
            while !is_over.load(Ordering::Relaxed) {
                if changing.read_at(&mut seen, 100).is_ok_and(|size| size == 64) && seen != [seen[0]; 64] {
                    wrong.fetch_add(1_000_000, Ordering::Relaxed);
                }
            }
        });
        for reader in readers {
            wrong.fetch_add(u64::from(reader.join().is_err()), Ordering::Relaxed);
        }
        std::thread::sleep(Duration::from_millis(150));
        is_over.store(true, Ordering::Relaxed);
        wrong.fetch_add(u64::from(look.join().is_err()), Ordering::Relaxed);
    });
    std::fs::remove_file("/tmp/var44-records").map_err(text)?;
    std::fs::remove_file("/tmp/var44-changing").map_err(text)?;
    let counts = taken.iter().map(|count| count.load(Ordering::Relaxed));
    match counts.enumerate().find(|&(_, count)| count != 1) {
        Some((number, count)) => Err(format!("record {number} was read {count} times")),
        None if wrong.load(Ordering::Relaxed) != 0 => Err(format!("{} wrong records", wrong.load(Ordering::Relaxed))),
        None => Ok(()),
    }
}

/// Writers and readers of one pipe. Each message arrives once and whole, and the end comes.
fn one_pipe_for_all() -> Answer {
    const WRITERS: u64 = 3;
    const MESSAGES: u64 = 400;
    let shared = Shared::new()?;
    let (mut from, to) = std::io::pipe().map_err(text)?;
    let mut pids = Vec::new();
    for who in 0..WRITERS {
        let mut to = to.try_clone().map_err(text)?;
        pids.push(child(|| {
            let is_sent = |number| to.write_all(&[who << 32 | number; 8].map(u64::to_le_bytes).concat()).is_ok();
            i32::from(!(0..MESSAGES).all(is_sent))
        })?);
    }
    drop(to);
    for _ in 0..3 {
        pids.push(child(|| {
            let mut message = [0u8; 64];
            loop {
                match from.read(&mut message) {
                    Ok(0) => return 0,
                    // A message is taken whole: all of them have this size.
                    Ok(64) if message.chunks(8).all(|word| word == &message[..8]) => {
                        shared.word(0).fetch_add(1, Ordering::Relaxed);
                        shared.word(1).fetch_add(u64::from_le_bytes(message[..8].try_into().unwrap_or_default()), Ordering::Relaxed);
                    }
                    _ => return 3,
                }
            }
        })?);
    }
    sum_of(pids.into_iter().map(wait))?;
    let sum: u64 = (0..WRITERS).map(|who| (who << 32) * MESSAGES + MESSAGES * (MESSAGES - 1) / 2).sum();
    match [0, 1].map(|i| shared.word(i).load(Ordering::Relaxed)) {
        [count, got] if (count, got) == (WRITERS * MESSAGES, sum) => Ok(()),
        got => Err(format!("messages and sum: {got:?} instead of {:?}", [WRITERS * MESSAGES, sum])),
    }
}

/// Pairs of programs that answer each other. One that is not woken would wait for a second.
fn pairs_that_talk() -> Answer {
    const TURNS: u32 = 1500;
    let mut pids = Vec::new();
    let began = Instant::now();
    for _ in 0..4 {
        let (mut a, mut b) = UnixStream::pair().map_err(text)?;
        let talk = |own: &mut UnixStream, starts: bool| -> i32 {
            let mut number = [0u8; 4];
            for turn in 0..TURNS {
                let is_sent = |own: &mut UnixStream| own.write_all(&turn.to_le_bytes()).is_ok();
                if starts && !is_sent(own) || own.read_exact(&mut number).is_err() || number != turn.to_le_bytes() || !starts && !is_sent(own) {
                    return 1;
                }
            }
            0
        };
        pids.push(child(|| talk(&mut a, true))?);
        pids.push(child(|| talk(&mut b, false))?);
    }
    sum_of(pids.into_iter().map(wait))?;
    println!("VAR-44: {} answers in {:?}", 4 * TURNS, began.elapsed());
    if began.elapsed() < Duration::from_secs(40) { Ok(()) } else { Err(format!("{:?}: somebody was not woken", began.elapsed())) }
}

/// Wrong addresses, and memory that another thread takes away while the kernel copies there.
fn places_that_go_away() -> Answer {
    let (mut from, mut to) = std::io::pipe().map_err(text)?;
    to.write_all(b"hello").map_err(text)?;
    let closed = pages(0, 1, PROT_NONE)?;
    let file = File::options().read(true).write(true).create(true).truncate(true).open("/tmp/var44-place").map_err(text)?;
    file.write_all_at(&[0xAB; 4 * PAGE as usize], 0).map_err(text)?;
    let fds = [from.as_raw_fd(), to.as_raw_fd(), file.as_raw_fd()].map(|fd| fd as u64);
    for address in [closed, closed + PAGE - 2, 1 << 47, 0xFFFF_8000_0000_0000, u64::MAX - 2] {
        let got = [call(SYS_READ, fds[0], address, 5), call(SYS_WRITE, fds[1], address, 5), call(SYS_READ, fds[2], address, 64)];
        if got != [EFAULT; 3] {
            return Err(format!("{address:#x}: {got:?}"));
        }
    }
    let mut message = [0; 8];
    if from.read(&mut message).map_err(text)? != 5 || &message[..5] != b"hello" {
        return Err("a wrong address has taken bytes away".into());
    }
    // `place` comes and goes. What it held goes to `others` at once.
    const OTHERS: u64 = 6;
    const PATTERN: u64 = 0x5AFE_5AFE_5AFE_5AFE;
    let place = pages(0, 4 + OTHERS, PROT_NONE)?;
    let (others, is_over, wrong) = (place + 4 * PAGE, AtomicBool::new(false), AtomicU64::new(0));
    let result = std::thread::scope(|scope| {
        for _ in 0..2 {
            scope.spawn(|| {
                while !is_over.load(Ordering::Relaxed) {
                    let got = call_pread(fds[2], place + 8, 3 * PAGE);
                    if got != 3 * PAGE as i64 && got != EFAULT {
                        wrong.store(got as u64, Ordering::Relaxed);
                    }
                }
            });
        }
        let began = Instant::now();
        let change = || -> Answer {
            while began.elapsed() < Duration::from_millis(800) {
                pages(place, 4, PROT_READ | PROT_WRITE)?;
                let end = Instant::now() + Duration::from_micros(60);
                while Instant::now() < end {}
                pages(place, 4, PROT_NONE)?;
                pages(others, OTHERS, PROT_READ | PROT_WRITE)?;
                let words = || (0..OTHERS * WORDS).map(|i| word(others + 8 * i));
                words().for_each(|word| word.store(PATTERN, Ordering::Relaxed));
                if let Some(found) = words().map(|word| word.load(Ordering::Relaxed)).find(|&found| found != PATTERN) {
                    return Err(format!("{found:#x} in the page of somebody else"));
                }
                pages(others, OTHERS, PROT_NONE)?;
            }
            Ok(())
        };
        let result = change();
        is_over.store(true, Ordering::Relaxed);
        result
    });
    call(SYS_MUNMAP, place, (4 + OTHERS) * PAGE, 0);
    call(SYS_MUNMAP, closed, PAGE, 0);
    std::fs::remove_file("/tmp/var44-place").map_err(text)?;
    result?;
    match wrong.into_inner() {
        0 => Ok(()),
        got => Err(format!("a read says {}", got as i64)),
    }
}

fn call_pread(fd: u64, to: u64, size: u64) -> i64 {
    // SAFETY: the kernel checks the address.
    unsafe { syscall4(SYS_PREAD64, fd, to, size, 0) }
}

/// Programs that are killed in the middle of all this leave nothing behind that stops the others.
fn killed_in_the_middle() -> Answer {
    let shared = Shared::new()?;
    let (from, to) = std::io::pipe().map_err(text)?;
    let work = |who: usize| -> i32 {
        let (mut from, mut to) = (&from, &to);
        let Ok(mut file) = File::options().append(true).create(true).open("/tmp/var44-killed") else { return 1 };
        loop {
            if let Ok(at) = pages(0, 8, PROT_READ | PROT_WRITE) {
                (0..8).for_each(|page| word(at + page * PAGE).store(1, Ordering::Relaxed));
                call(SYS_MUNMAP, at, 8 * PAGE, 0);
            }
            let is_working = file.write_all(b"line\n").is_ok() && to.write_all(&[1; 8]).is_ok() && from.read_exact(&mut [0; 8]).is_ok();
            shared.word(who).fetch_add(u64::from(is_working), Ordering::Relaxed);
        }
    };
    for round in 0..12 {
        let pids = (0..4).map(|who| child(|| work(who))).collect::<Result<Vec<_>, _>>()?;
        std::thread::sleep(Duration::from_millis(12));
        for &pid in &pids {
            call(SYS_KILL, pid, SIGKILL, 0);
        }
        if let Some(status) = pids.into_iter().map(wait).find(|&status| status != SIGKILL as i64) {
            return Err(format!("round {round}: status {status:#x}"));
        }
    }
    std::fs::remove_file("/tmp/var44-killed").map_err(text)?;
    if (0..4).all(|who| shared.word(who).load(Ordering::Relaxed) > 0) { Ok(()) } else { Err("somebody has done nothing".into()) }
}

pub fn run() -> Result<(), String> {
    let tests: [(&str, fn() -> Answer); 10] = [
        ("the same new pages", the_same_new_pages),
        ("pages go round", pages_go_round),
        ("copies after a fork", copies_after_a_fork),
        ("lines of several programs", lines_of_several_programs),
        ("dates of changes", dates_of_changes),
        ("a file read by several", a_file_read_by_several),
        ("one pipe for all", one_pipe_for_all),
        ("pairs that talk", pairs_that_talk),
        ("places that go away", places_that_go_away),
        ("killed in the middle", killed_in_the_middle),
    ];
    for (name, test) in tests {
        let began = Instant::now();
        test().map_err(|error| format!("{name}: {error}"))?;
        println!("VAR-44: {name} ({:?})", began.elapsed());
    }
    Ok(())
}
