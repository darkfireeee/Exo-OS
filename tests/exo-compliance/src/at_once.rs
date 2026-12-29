//! VAR-56: names, opened files and lives of programs, changed by several processors at the same time. What one of them does
//! never shows in what another one gets.

use crate::cores::{call, child, wait, Shared, SIGKILL};
use exo_abi::numbers::*;
use std::fs::{self, File};
use std::io::{ErrorKind, Read, Seek, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

type Answer = Result<(), String>;

const FOLDER: &str = "/tmp/at once";

fn text<E: std::fmt::Display>(error: E) -> String {
    error.to_string()
}

fn all_well(pids: Vec<u64>) -> Answer {
    let wrong: Vec<i64> = pids.into_iter().map(wait).filter(|&status| status != 0).collect();
    if wrong.is_empty() { Ok(()) } else { Err(format!("children: {wrong:x?}")) }
}

/// Bytes that say of which file they are, and how many there are.
fn content(number: u32, words: usize) -> Vec<u8> {
    [(number as u64) << 32 | words as u64].repeat(words).into_iter().flat_map(u64::to_le_bytes).collect()
}

fn is_whole(bytes: &[u8]) -> bool {
    let Some(first) = bytes.get(..8).and_then(|word| word.try_into().ok()).map(u64::from_le_bytes) else { return false };
    (first & 0xFFFF_FFFF) as usize * 8 == bytes.len() && bytes.chunks(8).all(|word| word == first.to_le_bytes())
}

/// A program replaces, moves and removes files without end. The others look for them by name: what they open is whole, and
/// stays so, whatever becomes of its name.
fn names_that_move() -> Answer {
    let shared = Shared::new()?;
    let (is_over, opened) = (shared.word(0), shared.word(1));
    for folder in ["one", "two"] {
        fs::create_dir_all(format!("{FOLDER}/{folder}")).map_err(text)?;
    }
    let place = |folder: &str, name: u32| format!("{FOLDER}/{folder}/{name}");
    let mover = child(|| {
        let mut number = 0u32;
        let began = Instant::now();
        while began.elapsed() < Duration::from_millis(900) {
            number += 1;
            let (name, new) = (number % 5, format!("{FOLDER}/new"));
            let is_done = fs::write(&new, content(number, 1 + (number as usize * 97) % 3000)).is_ok()
                && fs::rename(&new, place("one", name)).is_ok()
                && fs::rename(place("one", name), place("two", name)).is_ok()
                && (number % 3 != 0 || fs::remove_file(place("two", name)).is_ok());
            if !is_done {
                is_over.store(1, Ordering::Release);
                return 1;
            }
        }
        is_over.store(1, Ordering::Release);
        0
    })?;
    let look = |who: u32| -> i32 {
        let mut turn = who;
        while is_over.load(Ordering::Acquire) == 0 {
            turn = turn.wrapping_add(1);
            let path = place(["one", "two"][turn as usize % 2], turn % 5);
            match fs::metadata(&path) {
                Ok(about) if !about.is_file() || about.len() == 0 || about.len() % 8 != 0 => return 2,
                Err(error) if error.kind() != ErrorKind::NotFound => return 3,
                _ => {}
            }
            let mut file = match File::open(&path) {
                Ok(file) => file,
                Err(error) if error.kind() == ErrorKind::NotFound => continue,
                Err(_) => return 4,
            };
            let mut bytes = Vec::new();
            if file.read_to_end(&mut bytes).is_err() || !is_whole(&bytes) || file.metadata().map(|about| about.len()).ok() != Some(bytes.len() as u64) {
                return 5;
            }
            opened.fetch_add(1, Ordering::Relaxed);
        }
        0
    };
    let mut pids = vec![mover];
    for who in 0..3 {
        pids.push(child(|| look(who))?);
    }
    all_well(pids)?;
    if opened.load(Ordering::Relaxed) > 10 { Ok(()) } else { Err(format!("only {} files were seen", opened.load(Ordering::Relaxed))) }
}

/// Programs open the same files and their own ones, hundreds of times. Each number leads to the file that was asked for, and
/// none is lost.
fn numbers_lead_to_their_files() -> Answer {
    const FILES: u32 = 24;
    for number in 0..FILES {
        fs::write(format!("{FOLDER}/{number}"), content(number, 10 + number as usize)).map_err(text)?;
    }
    let work = |who: u32| -> i32 {
        let Ok(first) = File::open(FOLDER).map(|folder| folder.as_raw_fd()) else { return 1 };
        for turn in 0..60u32 {
            let opened: Vec<_> = (0..FILES).filter_map(|i| {
                let number = (i * 7 + who + turn) % FILES;
                File::open(format!("{FOLDER}/{number}")).ok().map(|file| (number, file))
            }).collect();
            if opened.len() != FILES as usize {
                return 2;
            }
            // Every other one goes first: the numbers left are given again meanwhile.
            let (kept, _gone): (Vec<_>, Vec<_>) = opened.into_iter().partition(|(number, _)| (number + turn) % 2 == 0);
            drop(_gone);
            for (number, mut file) in kept {
                let mut bytes = Vec::new();
                if file.metadata().map(|about| about.size()).ok() != Some(8 * (10 + u64::from(number))) || file.read_to_end(&mut bytes).is_err() || bytes != content(number, 10 + number as usize) {
                    return 3;
                }
            }
        }
        // The lowest number is free again.
        i32::from(File::open(FOLDER).map(|folder| folder.as_raw_fd()).ok() != Some(first)) * 4
    };
    all_well((0..4).map(|who| child(|| work(who))).collect::<Result<_, _>>()?)
}

/// Children read one opened file, that all of them have, and end while the others read: each record goes to one of them.
fn a_file_that_ends_with_its_readers() -> Answer {
    const RECORDS: u64 = 1500;
    const EACH: u64 = 25;
    let path = format!("{FOLDER}/records");
    let mut file = File::options().read(true).write(true).create(true).truncate(true).open(&path).map_err(text)?;
    let all: Vec<u8> = (0..RECORDS).flat_map(|number| [number; 8]).flat_map(u64::to_le_bytes).collect();
    file.write_all(&all).map_err(text)?;
    file.rewind().map_err(text)?;
    let shared = Shared::new()?;
    let (sum, count) = (shared.word(0), shared.word(1));
    let read = || -> i32 {
        let mut record = [0u8; 64];
        for _ in 0..EACH {
            match (&file).read(&mut record) {
                Ok(64) if record.chunks(8).all(|word| word == &record[..8]) => {
                    sum.fetch_add(u64::from_le_bytes(record[..8].try_into().unwrap_or_default()), Ordering::Relaxed);
                    count.fetch_add(1, Ordering::Relaxed);
                }
                _ => return 1,
            }
        }
        0
    };
    let mut left = RECORDS / EACH;
    while left != 0 {
        let now = left.min(6);
        all_well((0..now).map(|_| child(&read)).collect::<Result<_, _>>()?)?;
        left -= now;
    }
    match (count.load(Ordering::Relaxed), sum.load(Ordering::Relaxed)) {
        (RECORDS, got) if got == RECORDS * (RECORDS - 1) / 2 => Ok(()),
        got => Err(format!("records and sum: {got:?}")),
    }
}

/// Four programs make children without end. Each child has its own number, the memory of its parent as it was, and its parent
/// gets its status: nobody else's.
fn children_everywhere() -> Answer {
    const EACH: u64 = 120;
    /// A bit for each number that is in use.
    const NUMBERS: u64 = 512 * 64;
    let alive = Shared::new()?;
    let word = |pid: u64| alive.word((pid % NUMBERS / 64) as usize);
    let work = |who: u64| -> i32 {
        let own = std::process::id() as u64;
        let mut memory = vec![0u64; 3000];
        for turn in 0..EACH {
            memory.iter_mut().enumerate().for_each(|(i, word)| *word = who << 40 | turn << 20 | i as u64);
            let made = child(|| {
                let pid = std::process::id() as u64;
                let bit = 1 << (pid % 64);
                if call(SYS_GETPPID, 0, 0, 0) as u64 != own || word(pid).fetch_or(bit, Ordering::AcqRel) & bit != 0 {
                    return 101;
                }
                let is_same = memory.iter().enumerate().all(|(i, &word)| word == who << 40 | turn << 20 | i as u64);
                memory.fill(u64::MAX);
                word(pid).fetch_and(!bit, Ordering::AcqRel);
                if is_same { (1 + (who * 31 + turn) % 90) as i32 } else { 102 }
            });
            let Ok(pid) = made else { return 1 };
            let status = wait(pid);
            if status != ((1 + (who * 31 + turn) % 90) << 8) as i64 {
                eprintln!("VAR-56: child {pid} of {who}: {status:#x}");
                return 2;
            }
            if memory.iter().enumerate().any(|(i, &word)| word != who << 40 | turn << 20 | i as u64) {
                return 3;
            }
        }
        0
    };
    all_well((0..4).map(|who| child(|| work(who))).collect::<Result<_, _>>()?)
}

/// A thread makes children while others write: what they have written is never lost, and never seen changing by a child.
fn children_of_a_program_that_works() -> Answer {
    const PAGES: usize = 64;
    let words: Vec<AtomicU64> = (0..PAGES * 512).map(|_| AtomicU64::new(0)).collect();
    let (is_over, lost) = (AtomicBool::new(false), AtomicU64::new(0));
    let result = std::thread::scope(|scope| {
        for who in 0..2usize {
            let (words, is_over, lost) = (&words, &is_over, &lost);
            scope.spawn(move || {
                let mut value = 0;
                while !is_over.load(Ordering::Relaxed) {
                    value += 1;
                    let own = || words.iter().skip(who).step_by(512);
                    own().for_each(|word| word.store(value, Ordering::Relaxed));
                    lost.fetch_add(own().filter(|word| word.load(Ordering::Relaxed) != value).count() as u64, Ordering::Relaxed);
                }
            });
        }
        let result = (0..60).try_for_each(|_| {
            let look = || {
                let see = || words.iter().step_by(512).map(|word| word.load(Ordering::Relaxed)).collect::<Vec<_>>();
                let before = see();
                std::thread::sleep(Duration::from_millis(1));
                i32::from(see() != before)
            };
            match wait(child(look)?) {
                0 => Ok(()),
                status => Err(format!("the memory of a child changes: {status:#x}")),
            }
        });
        is_over.store(true, Ordering::Relaxed);
        result
    });
    result?;
    match lost.into_inner() {
        0 => Ok(()),
        lost => Err(format!("{lost} words are lost")),
    }
}

/// Four programs have the same end of a socket, and end at the same time. The other end hears each of them, then that they
/// are all gone: once, and not before.
fn the_last_one_closes() -> Answer {
    for round in 0..120 {
        let (mut here, there) = UnixStream::pair().map_err(text)?;
        let pids = (0..4u8).map(|who| child(|| i32::from((&there).write_all(&[who]).is_err()))).collect::<Result<Vec<_>, _>>()?;
        drop(there);
        here.set_read_timeout(Some(Duration::from_secs(5))).map_err(text)?;
        let mut heard = Vec::new();
        here.read_to_end(&mut heard).map_err(|error| format!("round {round}: {error}"))?;
        heard.sort_unstable();
        if heard != [0, 1, 2, 3] {
            return Err(format!("round {round}: {heard:?}"));
        }
        all_well(pids)?;
    }
    Ok(())
}

/// Programs that are killed while they open files and make children. What they had is free afterwards.
fn killed_while_they_start_others() -> Answer {
    let path = format!("{FOLDER}/victim");
    fs::write(&path, content(1, 100)).map_err(text)?;
    let shared = Shared::new()?;
    for round in 0..15u64 {
        let work = |who: usize| -> i32 {
            loop {
                let opened: Vec<_> = (0..10).filter_map(|_| File::open(&path).ok()).collect();
                if let Ok(pid) = child(|| i32::from(opened.len() != 10)) {
                    shared.word(who).fetch_add(u64::from(wait(pid) == 0), Ordering::Relaxed);
                }
            }
        };
        let pids = (0..4).map(|who| child(|| work(who))).collect::<Result<Vec<_>, _>>()?;
        std::thread::sleep(Duration::from_millis(8 + round));
        for &pid in &pids {
            call(SYS_KILL, pid, SIGKILL, 0);
        }
        if let Some(status) = pids.into_iter().map(wait).find(|&status| status != SIGKILL as i64) {
            return Err(format!("round {round}: status {status:#x}"));
        }
    }
    let done: u64 = (0..4).map(|who| shared.word(who).load(Ordering::Relaxed)).sum();
    fs::remove_file(&path).map_err(text)?;
    if done > 0 { Ok(()) } else { Err("nobody has done anything".into()) }
}

pub fn run() -> Result<(), String> {
    let tests: [(&str, fn() -> Answer); 7] = [
        ("names that move", names_that_move),
        ("numbers lead to their files", numbers_lead_to_their_files),
        ("a file that ends with its readers", a_file_that_ends_with_its_readers),
        ("children everywhere", children_everywhere),
        ("children of a program that works", children_of_a_program_that_works),
        ("the last one closes", the_last_one_closes),
        ("killed while they start others", killed_while_they_start_others),
    ];
    for (name, test) in tests {
        fs::create_dir_all(FOLDER).map_err(text)?;
        let began = Instant::now();
        let result = test().map_err(|error| format!("{name}: {error}"));
        fs::remove_dir_all(FOLDER).map_err(text)?;
        result?;
        println!("VAR-56: {name} ({:?})", began.elapsed());
    }
    Ok(())
}
