//! VAR-48: the pages of files that programs share (`mmap(MAP_SHARED)`) come back once nobody shows them, and not before.

use crate::cores::{child, wait};
use crate::raw::*;
use crate::security_and_phoenix::free_memory;
use exo_abi::numbers::*;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::time::{Duration, Instant};

const PAGE: usize = 4096;
const SIZE: usize = 4 << 20;
const FOLDER: &str = "/tmp/shared files";

struct Shown {
    at: *mut u8,
    size: usize,
}

impl Shown {
    fn new(file: &File, size: usize) -> Result<Self, String> {
        // SAFETY: a new mapping of this file, that nothing else uses.
        let at = unsafe { syscall6(SYS_MMAP, 0, size as u64, PROT_READ | PROT_WRITE, MAP_SHARED, file.as_raw_fd() as u64, 0) };
        if at < 0 { Err(format!("mmap: {at}")) } else { Ok(Self { at: at as *mut u8, size }) }
    }

    fn write(&self, value: u8) {
        // SAFETY: inside the mapping.
        (0..self.size).step_by(PAGE).for_each(|i| unsafe { self.at.add(i).write_volatile(value) });
    }

    fn is_all(&self, value: u8) -> bool {
        // SAFETY: inside the mapping.
        (0..self.size).step_by(PAGE).all(|i| unsafe { self.at.add(i).read_volatile() } == value)
    }
}

impl Drop for Shown {
    fn drop(&mut self) {
        // SAFETY: the mapping made above, that nothing uses any more.
        unsafe { syscall2(SYS_MUNMAP, self.at as u64, self.size as u64) };
    }
}

fn new_file(name: &str, size: usize) -> Result<File, String> {
    let path = format!("{FOLDER}/{name}");
    let mut file = OpenOptions::new().read(true).write(true).create(true).truncate(true).open(&path).map_err(|error| format!("{path}: {error}"))?;
    file.write_all(&vec![1; size]).map_err(|error| format!("{path}: {error}"))?;
    Ok(file)
}

fn text<E: std::fmt::Display>(error: E) -> String {
    error.to_string()
}

pub fn run() -> Result<(), String> {
    fs::create_dir_all(FOLDER).map_err(text)?;
    let done = pages_are_kept_as_long_as_somebody_shows_them().and_then(|()| pages_come_back());
    fs::remove_dir_all(FOLDER).map_err(text)?;
    done
}

/// The first one to show a file leaves, others take new pages meanwhile, and the child still has its own.
fn pages_are_kept_as_long_as_somebody_shows_them() -> Result<(), String> {
    const SMALL: usize = 64 * PAGE;
    let file = new_file("kept", SMALL)?;
    let shown = Shown::new(&file, SMALL)?;
    shown.write(2);
    let pid = child(|| {
        for value in 3..40u8 {
            shown.write(value);
            std::thread::sleep(Duration::from_millis(5));
            if !shown.is_all(value) {
                return 1;
            }
        }
        0
    })
    .map_err(|errno| format!("fork: {errno}"))?;
    drop(shown);
    for round in 0..30 {
        let other = new_file(&format!("other {round}"), SMALL)?;
        Shown::new(&other, SMALL)?.write(0xEE);
    }
    if wait(pid) != 0 {
        return Err("a page was given to somebody else while a program had it".into());
    }
    // What the last one has written is in the file, and in the memory of the next one.
    let again = Shown::new(&file, SMALL)?;
    let mut bytes = Vec::new();
    File::open(format!("{FOLDER}/kept")).and_then(|mut file| file.read_to_end(&mut bytes)).map_err(text)?;
    if !again.is_all(39) || bytes.len() != SMALL || !bytes.iter().step_by(PAGE).all(|&byte| byte == 39) {
        return Err("what was written through the memory is lost".into());
    }
    for round in 0..30 {
        let bytes = fs::read(format!("{FOLDER}/other {round}")).map_err(text)?;
        if !bytes.iter().step_by(PAGE).all(|&byte| byte == 0xEE) {
            return Err(format!("file {round}: another content"));
        }
    }
    Ok(())
}

/// A program shows half of the memory of the machine, one small file after the other.
fn pages_come_back() -> Result<(), String> {
    let before = free_memory();
    let rounds = before as usize / 2 / SIZE;
    for round in 0..rounds {
        let file = new_file("one", SIZE)?;
        Shown::new(&file, SIZE)?.write(round as u8);
        fs::remove_file(format!("{FOLDER}/one")).map_err(text)?;
    }
    let deadline = Instant::now() + Duration::from_secs(15);
    while free_memory() + (32 << 20) < before {
        if Instant::now() > deadline {
            return Err(format!("{} MiB of {} never came back", (before - free_memory()) >> 20, (rounds * SIZE) >> 20));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    Ok(())
}
