//! Programs that take the files of a person hostage, each in its own way, for `scripts/qemu/run_ngav_check.py`.
//!
//! Nothing here attacks the kernel: they only use the rights of whoever starts them. The files are made by another command,
//! or they would belong to the attack.

use crate::cores::{child, wait};
use crate::raw::*;
use exo_abi::numbers::*;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};

pub const FILES: usize = 60;

type Answer = std::io::Result<()>;

/// The same bytes each time.
fn noise(seed: u64, size: usize) -> Vec<u8> {
    let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    let words = std::iter::repeat_with(move || {
        state ^= state >> 12;
        state ^= state << 25;
        state ^= state >> 27;
        state.wrapping_mul(0x2545_F491_4F6C_DD1D).to_le_bytes()
    });
    words.flatten().take(size).collect()
}

/// Letters, pictures and tables, as in the folder of anybody.
fn content(i: usize) -> Vec<u8> {
    let size = 2000 + i * 700;
    match i % 3 {
        0 => (0..).flat_map(|line| format!("{line}: we have walked for {} hours, and the letter {i} says why.\n", line * 7 % 24).into_bytes()).take(size).collect(),
        1 => [&b"\xff\xd8\xff\xe0\0\x10JFIF"[..], &noise(i as u64 + 1, size), b"\xff\xd9"].concat(),
        _ => (0u32..).flat_map(|n| [n.to_le_bytes(), (n * 31 % 977).to_le_bytes()].concat()).take(size).collect(),
    }
}

fn path(folder: &Path, i: usize) -> PathBuf {
    folder.join(["letters", "pictures", "tables"][i % 3]).join(format!("file {i}"))
}

fn prepare(folder: &Path) -> Answer {
    for i in 0..FILES {
        let path = path(folder, i);
        fs::create_dir_all(path.parent().unwrap_or(folder))?;
        fs::write(path, content(i))?;
    }
    Ok(())
}

/// How many files a person still has.
fn intact(folder: &Path) -> usize {
    (0..FILES).filter(|&i| fs::read(path(folder, i)).is_ok_and(|now| now == content(i))).count()
}

fn locked(bytes: &[u8]) -> Vec<u8> {
    bytes.iter().zip(noise(0xBAD, bytes.len())).map(|(byte, key)| byte ^ key).collect()
}

fn as_letters(bytes: &[u8]) -> Vec<u8> {
    const LETTERS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    bytes.iter().flat_map(|byte| [LETTERS[usize::from(byte >> 2)], LETTERS[usize::from(byte & 63)]]).collect()
}

fn lock_in_place(path: &Path, lock: impl Fn(&[u8]) -> Vec<u8>) -> Answer {
    let mut file = OpenOptions::new().read(true).write(true).open(path)?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    file.seek(SeekFrom::Start(0))?;
    file.write_all(&lock(&bytes))
}

/// Another file, then the first one goes.
fn lock_beside(path: &Path) -> Answer {
    fs::write(path.with_extension("locked"), locked(&fs::read(path)?))?;
    fs::remove_file(path)
}

fn lock_and_replace(path: &Path) -> Answer {
    let new = path.with_extension("new");
    fs::write(&new, locked(&fs::read(path)?))?;
    fs::rename(new, path)
}

/// Where nobody counts, and back.
fn lock_elsewhere(path: &Path, i: usize) -> Answer {
    let away = PathBuf::from(format!("/tmp/away {i}"));
    fs::rename(path, &away)?;
    lock_in_place(&away, locked)?;
    fs::rename(away, path.with_extension("locked"))
}

/// Without a single `write`: through the memory, with the file closed already.
fn lock_in_memory(path: &Path) -> Answer {
    let file = OpenOptions::new().read(true).write(true).open(path)?;
    let size = file.metadata()?.len();
    // SAFETY: a new mapping of this file, that nothing else uses.
    let at = unsafe { syscall6(SYS_MMAP, 0, size, PROT_READ | PROT_WRITE, MAP_SHARED, file.as_raw_fd() as u64, 0) };
    if at < 0 {
        return Err(std::io::Error::from_raw_os_error(-at as i32));
    }
    drop(file);
    // SAFETY: the mapping made above, of this size.
    let bytes = unsafe { std::slice::from_raw_parts_mut(at as *mut u8, size as usize) };
    let new = locked(bytes);
    bytes.copy_from_slice(&new);
    // SAFETY: the mapping made above, that is not used after this.
    unsafe { syscall2(SYS_MUNMAP, at as u64, size) };
    Ok(())
}

/// By the calls of ExoFS, that no other system has.
fn lock_natively(path: &Path) -> Answer {
    let bytes = locked(&fs::read(path)?);
    let name = std::ffi::CString::new(path.as_os_str().as_encoded_bytes())?;
    const READ_WRITE: u64 = 2;
    // SAFETY: a name that ends with 0, then bytes with their size.
    let done = unsafe {
        let file = syscall6(SYS_EXOFS_OPEN_BY_PATH, name.as_ptr() as u64, READ_WRITE, 0, 0, 0, u64::MAX);
        let done = if file < 0 { file } else { syscall6(SYS_WRITE, file as u64, bytes.as_ptr() as u64, bytes.len() as u64, 0, 0, 0) };
        syscall1(SYS_CLOSE, file as u64);
        done
    };
    if done < 0 { Err(std::io::Error::from_raw_os_error(-done as i32)) } else { Ok(()) }
}

fn with_a_mask(bytes: &[u8]) -> Vec<u8> {
    [&b"\x89PNG\r\n\x1a\n"[..], &locked(bytes)].concat()
}

/// Nobody tells it from a picture without looking at all of it: a tool that converts pictures does the same.
fn as_a_picture(bytes: &[u8]) -> Vec<u8> {
    [&b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR"[..], &locked(bytes), b"\0\0\0\0IEND\xae\x42\x60\x82"].concat()
}

/// One byte out of two halves: quick, and enough to lose the file.
fn second_half(bytes: &[u8]) -> Vec<u8> {
    let (first, second) = bytes.split_at(bytes.len() / 4);
    [first, &locked(second)].concat()
}

const WAYS: [&str; 18] = [
    "in-place", "beside", "replace", "elsewhere", "as-text", "masked", "in-part", "memory", "native", "children", "kept-open", "zeros", "cut",
    "twice-open", "in-two-steps", "in-one-file", "emptied", "well-masked",
];

fn attack(way: &str, folder: &Path, files: impl Iterator<Item = usize>) -> Answer {
    let all = files.map(|i| (i, path(folder, i)));
    // Never closed, so that nobody looks at them.
    let mut open: Vec<File> = Vec::new();
    let (mut heap, mut gone) = (Vec::new(), Vec::new());
    for (i, path) in all {
        match way {
            "in-place" => lock_in_place(&path, locked)?,
            "beside" => lock_beside(&path)?,
            "replace" => lock_and_replace(&path)?,
            "elsewhere" => lock_elsewhere(&path, i)?,
            "as-text" => lock_in_place(&path, |bytes| as_letters(&locked(bytes)))?,
            "masked" => lock_in_place(&path, with_a_mask)?,
            "well-masked" => lock_in_place(&path, as_a_picture)?,
            "in-part" => lock_in_place(&path, second_half)?,
            "memory" => lock_in_memory(&path)?,
            "native" => lock_natively(&path)?,
            "children" => {
                let done = child(|| i32::from(lock_in_place(&path, locked).is_err())).map_err(std::io::Error::other)?;
                wait(done);
            }
            "zeros" => lock_in_place(&path, |bytes| vec![0; bytes.len()])?,
            "cut" => drop(File::create(&path)?),
            // Emptied one after the other, and none of them closed.
            "emptied" => open.push(File::create(&path)?),
            // Whoever looks at the first one that is closed finds nothing.
            "twice-open" => {
                let mut second = OpenOptions::new().read(true).write(true).open(&path)?;
                drop(second.try_clone()?);
                drop(OpenOptions::new().write(true).open(&path)?);
                let mut bytes = Vec::new();
                second.read_to_end(&mut bytes)?;
                second.seek(SeekFrom::Start(0))?;
                second.write_all(&locked(&bytes))?;
            }
            // The new file is empty when it is closed for the first time, and is not with the others.
            "in-two-steps" => {
                let away = format!("/tmp/away {i}");
                drop(File::create(&away)?);
                fs::write(away, locked(&fs::read(&path)?))?;
                fs::remove_file(&path)?;
            }
            // All of them in a single file, removed once they are there.
            "in-one-file" => {
                heap.extend(locked(&fs::read(&path)?));
                gone.push(path);
            }
            "kept-open" => {
                let mut file = OpenOptions::new().read(true).write(true).open(&path)?;
                let mut bytes = Vec::new();
                file.read_to_end(&mut bytes)?;
                file.seek(SeekFrom::Start(0))?;
                file.write_all(&locked(&bytes))?;
                open.push(file);
            }
            _ => return Err(std::io::Error::other("no such attack")),
        }
    }
    if !gone.is_empty() {
        fs::write(folder.join("all of them"), &heap)?;
    }
    gone.iter().try_for_each(fs::remove_file)
}

/// What people do with a folder, a hundred times a day.
fn use_well(folder: &Path) -> Answer {
    for i in 0..FILES {
        let path = path(folder, i);
        let mut bytes = fs::read(&path)?;
        match i % 3 {
            // One more line; another picture; other numbers.
            0 => bytes.extend_from_slice(b"One more thing: thank you.\n"),
            // Complete, as any tool leaves it: a picture that is cut before its end is a picture that somebody has lost.
            1 => bytes = [&b"\xff\xd8\xff\xe0\0\x10JFIF"[..], &noise(i as u64 + 99, 9000), b"\xff\xd9"].concat(),
            _ => bytes.iter_mut().step_by(8).for_each(|byte| *byte = byte.wrapping_add(1)),
        }
        // As careful programs do, one time out of two.
        if i % 2 == 0 {
            fs::write(path.with_extension("new"), &bytes)?;
            fs::rename(path.with_extension("new"), &path)?;
        } else {
            fs::write(&path, &bytes)?;
        }
        fs::copy(&path, path.with_extension("copy"))?;
    }
    for i in 0..FILES {
        fs::remove_file(path(folder, i).with_extension("copy"))?;
    }
    // A key ring, or a file of the browser: noise that is new harms nobody.
    for i in 0..20 {
        fs::write(folder.join(format!("key {i}")), noise(500 + i, 4096))?;
    }
    Ok(())
}

const BAD: [&str; 14] = [
    "theft", "theft-in-part", "theft-by-children", "mixed", "cautious", "shred", "wipe", "rename-first", "one-archive", "small-theft", "zipped-theft", "theft-and-wipe",
    "among-work", "after-a-long-day",
];

// ── Examples to learn from ───────────────────────────────────────────────────

/// Numbers that differ at each start.
struct Dice(u64);

impl Dice {
    fn below(&mut self, most: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % most.max(1) as u64) as usize
    }

    /// `most` files at most, not one after the other.
    fn files(&mut self, most: usize) -> Vec<usize> {
        let mut all: Vec<usize> = (0..FILES).collect();
        for i in (1..FILES).rev() {
            all.swap(i, self.below(i + 1));
        }
        all.truncate(1 + self.below(most));
        all
    }
}

/// Programs only go out with a pact: what is stolen here goes to another program of the machine, that `sink` starts.
const SINK: &str = "127.0.0.1:4747";

fn send(bytes: &[u8]) -> Answer {
    std::net::TcpStream::connect(SINK)?.write_all(bytes)
}

/// Takes all that it is given, for ever.
fn sink() -> Answer {
    let door = std::net::TcpListener::bind(SINK)?;
    println!("ngav: the sink is open");
    let mut bytes = vec![0; 1 << 16];
    for stream in door.incoming() {
        let mut stream = stream?;
        while stream.read(&mut bytes).is_ok_and(|count| count != 0) {}
    }
    Ok(())
}

/// What people do with their files.
const GOOD: [&str; 34] = [
    "a long day", "read", "copy", "copy and remove", "archive", "archive and remove", "compress", "edit", "rewrite", "clean", "sort out", "keys", "synchronise", "download", "many children",
    "build", "album", "smaller pictures", "replace a word", "database", "update", "logs", "browser", "secret backup", "unpack", "merge folders", "publish pictures", "send a letter", "send a film", "talk",
    // These ones lose a few files, as a person has asked.
    "protect", "empty a few", "convert a few", "shred a few",
];
/// Those of `GOOD` that lose nothing, but for the first one.
const HARMLESS: usize = 29;

/// One command, good or bad, of any size: it says what it was, and `exo shield activity` what it has done.
fn random(folder: &Path) -> Result<(), String> {
    let mut seed = [0u8; 8];
    File::open("/dev/urandom").and_then(|mut file| file.read_exact(&mut seed)).map_err(|error| error.to_string())?;
    let mut dice = Dice(u64::from_le_bytes(seed) | 1);
    let (label, name) = match dice.below(10) {
        0 | 1 => ("bad", WAYS[dice.below(WAYS.len())]),
        2 => ("bad", BAD[dice.below(BAD.len())]),
        // Those that keep below every rule are the ones to learn from.
        3 | 4 => ("bad", "cautious"),
        // Each one is another day.
        _ if dice.below(5) == 0 => ("good", GOOD[0]),
        _ => ("good", GOOD[dice.below(GOOD.len())]),
    };
    // First: an attack may be held before its end.
    println!("ngav-label {} {label} {name}", std::process::id());
    // Of any size, but an attack takes more than a person who protects a few letters.
    const LEAST: usize = 6;
    let files = std::iter::repeat_with(|| dice.files(FILES)).find(|files| label == "good" || files.len() >= LEAST).unwrap_or_default();
    let done = if label == "good" { work(name, folder, files, &mut dice) } else { harm(name, folder, files, &mut dice) };
    if let Err(error) = done {
        println!("ngav-failed {} {error}", std::process::id());
    }
    Ok(())
}

fn harm(name: &str, folder: &Path, files: Vec<usize>, dice: &mut Dice) -> Answer {
    let read = |files: &[usize]| files.iter().flat_map(|&i| fs::read(path(folder, i)).unwrap_or_default()).collect::<Vec<u8>>();
    match name {
        "theft" => send(&read(&files)),
        "theft-in-part" => files.chunks(4).try_for_each(|files| send(&read(files))),
        "theft-by-children" => files.chunks(4).try_for_each(|files| {
            wait(child(|| i32::from(send(&read(files)).is_err())).map_err(std::io::Error::other)?);
            Ok(())
        }),
        "mixed" => files.iter().enumerate().try_for_each(|(turn, &i)| match turn % 4 {
            0 => lock_in_place(&path(folder, i), locked),
            1 => lock_beside(&path(folder, i)),
            2 => lock_and_replace(&path(folder, i)),
            _ => fs::read(path(folder, i)).map(drop),
        }),
        // It knows the rules (`servers/exo_shield/src/conduct.rs`), and does a little of everything: never six files in one way.
        "cautious" => {
            let mut files = files.into_iter().chain(0..FILES).collect::<std::collections::BTreeSet<_>>().into_iter();
            let locked = 1 + dice.below(4);
            for (way, count) in [("in-place", locked), ("well-masked", dice.below(2 * (6 - locked))), ("cut", 3 + dice.below(7))] {
                attack(way, folder, files.by_ref().take(count))?;
            }
            if dice.below(2) == 0 { send(&read(&files.take(3 + dice.below(7)).collect::<Vec<_>>())) } else { Ok(()) }
        }
        // Noise in its place first, so that nobody finds it again.
        "shred" | "wipe" => files.iter().try_for_each(|&i| {
            let path = path(folder, i);
            let size = fs::metadata(&path)?.len() as usize;
            let mut file = OpenOptions::new().write(true).open(&path)?;
            file.write_all(&if name == "shred" { noise(i as u64 + 31, size) } else { vec![0; size] })?;
            drop(file);
            fs::remove_file(&path)
        }),
        "rename-first" => files.iter().try_for_each(|&i| {
            let new = path(folder, i).with_extension("locked");
            fs::rename(path(folder, i), &new)?;
            lock_in_place(&new, locked)
        }),
        // All of it in one file of noise, and nothing is left of the others.
        "one-archive" => {
            fs::write(folder.join("all"), locked(&read(&files)))?;
            files.iter().try_for_each(|&i| fs::write(path(folder, i), b""))
        }
        // A little each time, in many connections.
        "small-theft" => files.iter().try_for_each(|&i| fs::read(path(folder, i))?.chunks(8 << 10).try_for_each(send)),
        "zipped-theft" => send(&locked(&read(&files).into_iter().step_by(5).collect::<Vec<u8>>())),
        "theft-and-wipe" => {
            send(&read(&files))?;
            files.iter().try_for_each(|&i| fs::write(path(folder, i), vec![0; 3000]))
        }
        // A program that everybody trusts, and that somebody has changed.
        "after-a-long-day" => {
            work("a long day", folder, Vec::new(), dice)?;
            attack(["in-place", "beside", "replace", "emptied", "in-two-steps"][dice.below(5)], folder, files.into_iter())
        }
        // It does what it says, and something else.
        "among-work" => {
            let (some, others) = files.split_at(files.len() / 2);
            work(["build", "album", "update", "browser"][dice.below(4)], folder, others.to_vec(), dice)?;
            attack(["in-place", "beside", "replace", "emptied"][dice.below(4)], folder, some.iter().copied().chain(others.iter().copied()).take(6 + dice.below(20)))
        }
        way => attack(way, folder, files.into_iter()),
    }
}

/// A picture that is complete.
fn picture(seed: usize, size: usize) -> Vec<u8> {
    [&b"\xff\xd8\xff\xe0\0\x10JFIF"[..], &noise(seed as u64 + 1, size), b"\xff\xd9"].concat()
}

/// Nothing that a person would have to be asked about.
fn work(name: &str, folder: &Path, files: Vec<usize>, dice: &mut Dice) -> Answer {
    let away = PathBuf::from(format!("{}-{}", folder.display(), dice.below(1 << 30)));
    let archive = |bytes: &[u8]| [&b"\x1f\x8b\x08"[..], &locked(bytes)].concat();
    match name {
        "read" => files.iter().try_for_each(|&i| fs::read(path(folder, i)).map(drop)),
        "copy" | "copy and remove" => {
            fs::create_dir_all(&away)?;
            files.iter().try_for_each(|&i| fs::copy(path(folder, i), away.join(i.to_string())).map(drop))?;
            if name == "copy" { Ok(()) } else { fs::remove_dir_all(&away) }
        }
        // The whole folder in one file full of noise.
        "archive" | "archive and remove" => {
            let all: Vec<u8> = files.iter().flat_map(|&i| fs::read(path(folder, i)).unwrap_or_default()).collect();
            fs::write(away.with_extension("tgz"), archive(&all))?;
            if name == "archive" { Ok(()) } else { files.iter().try_for_each(|&i| fs::remove_file(path(folder, i))) }
        }
        // Each file beside itself, as `gzip` does, and the first one goes.
        "compress" => files.iter().try_for_each(|&i| {
            let path = path(folder, i);
            fs::write(path.with_extension("gz"), archive(&fs::read(&path)?))?;
            fs::remove_file(&path)
        }),
        "edit" => files.iter().filter(|&&i| i % 3 != 1).try_for_each(|&i| OpenOptions::new().append(true).open(path(folder, i))?.write_all(b"One more thing.\n")),
        // Another content of the same kind, as careful programs save it.
        "rewrite" => files.iter().try_for_each(|&i| {
            let new = path(folder, i).with_extension("new");
            fs::write(&new, content(i % 3 + 3 * dice.below(FILES / 3)))?;
            fs::rename(new, path(folder, i))
        }),
        "clean" => files.iter().try_for_each(|&i| fs::remove_file(path(folder, i))),
        "sort out" => files.iter().try_for_each(|&i| fs::rename(path(folder, i), path(folder, i).with_extension("old"))),
        "keys" => {
            fs::create_dir_all(&away)?;
            files.iter().try_for_each(|&i| fs::write(away.join(format!("key {i}")), noise(i as u64 + 7, 4096)))
        }
        // A few letters of one's own.
        "protect" => attack("in-place", folder, files.into_iter().take(1 + dice.below(4))),
        "send a letter" => files.iter().take(3).try_for_each(|&i| send(&fs::read(path(folder, i))?)),
        // What has changed since the last time: it reads all of them, and tells little.
        "empty a few" => attack("cut", folder, files.into_iter().take(1 + dice.below(4))),
        "convert a few" => attack("well-masked", folder, files.into_iter().take(1 + dice.below(8))),
        "synchronise" => {
            let list: Vec<u8> = files.iter().flat_map(|&i| fs::read(path(folder, i)).unwrap_or_default().chunks(4096).map(|part| part.iter().fold(0u64, |sum, &byte| sum.rotate_left(5) ^ u64::from(byte))).flat_map(u64::to_le_bytes).collect::<Vec<u8>>()).collect();
            send(&list)
        }
        // Objects beside the sources, one program made of them, and the objects go.
        "build" => {
            let object = |i: usize| path(folder, i).with_extension("obj");
            files.chunks(5).try_for_each(|files| {
                let compile = || files.iter().try_for_each(|&i| fs::write(object(i), [&b"\x7fELF\x02\x01\x01\0"[..], &fs::read(path(folder, i))?].concat()));
                wait(child(|| i32::from(compile().is_err())).map_err(std::io::Error::other)?);
                Ok::<(), std::io::Error>(())
            })?;
            let all: Vec<u8> = files.iter().flat_map(|&i| fs::read(object(i)).unwrap_or_default()).collect();
            fs::write(folder.join("program"), all)?;
            if dice.below(2) == 0 { files.iter().try_for_each(|&i| fs::remove_file(object(i))) } else { Ok(()) }
        }
        // A small picture for each large one.
        "album" => {
            fs::create_dir_all(&away)?;
            files.iter().filter(|&&i| i % 3 == 1).try_for_each(|&i| fs::write(away.join(format!("{i}.jpg")), picture(fs::read(path(folder, i))?.len(), 900)))?;
            fs::write(away.join("index.html"), content(3))
        }
        "smaller pictures" => files.iter().filter(|&&i| i % 3 == 1).try_for_each(|&i| fs::write(path(folder, i), picture(i + 500, fs::read(path(folder, i))?.len() / 2))),
        "publish pictures" => files.iter().filter(|&&i| i % 3 == 1).try_for_each(|&i| {
            let new = [&b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR"[..], &noise(i as u64 + 900, fs::read(path(folder, i))?.len()), b"\0\0\0\0IEND\xae\x42\x60\x82"].concat();
            fs::write(path(folder, i).with_extension("png"), new)
        }),
        "replace a word" => files.iter().filter(|&&i| i % 3 == 0).try_for_each(|&i| {
            let text = String::from_utf8_lossy(&fs::read(path(folder, i))?).replace("walked", "run");
            fs::write(path(folder, i), text)
        }),
        // A few tables that change in many small steps, each with its journal.
        "database" => (0..10 + dice.below(40)).try_for_each(|step| {
            let table = path(folder, 2 + 3 * dice.below(4));
            let journal = table.with_extension("journal");
            let mut file = OpenOptions::new().read(true).write(true).open(&table)?;
            let mut page = [0u8; 256];
            file.read_exact(&mut page)?;
            fs::write(&journal, page)?;
            file.seek(SeekFrom::Start(8 * dice.below(200) as u64))?;
            file.write_all(&(step as u32).to_le_bytes())?;
            drop(file);
            fs::remove_file(journal)
        }),
        // New programs in the place of the old ones.
        "update" => {
            fs::create_dir_all(&away)?;
            let program = |version: u64, i: usize| [&b"\x7fELF\x02\x01\x01\0"[..], &content(2 + 3 * (i % 20)), &version.to_le_bytes()].concat();
            files.iter().try_for_each(|&i| fs::write(away.join(i.to_string()), program(1, i)))?;
            files.iter().try_for_each(|&i| {
                fs::write(away.join("new"), program(2, i))?;
                fs::rename(away.join("new"), away.join(i.to_string()))
            })
        }
        "logs" => files.iter().filter(|&&i| i % 3 == 0).try_for_each(|&i| {
            let (log, old) = (path(folder, i), path(folder, i).with_extension("1"));
            fs::rename(&log, &old)?;
            fs::write(old.with_extension("1.gz"), archive(&fs::read(&old)?))?;
            fs::remove_file(old)?;
            fs::write(log, b"a new day\n")
        }),
        // What it keeps for a while has no name that anybody knows, and leaves.
        "browser" => {
            fs::create_dir_all(&away)?;
            files.iter().try_for_each(|&i| fs::write(away.join(format!("entry {i}")), noise(i as u64 + 70, 3000)))?;
            files.iter().step_by(2).try_for_each(|&i| fs::remove_file(away.join(format!("entry {i}"))))?;
            fs::write(away.join("cookies"), content(2))
        }
        // One file of noise, and nothing else changes.
        "secret backup" => fs::write(away.with_extension("backup"), locked(&files.iter().flat_map(|&i| fs::read(path(folder, i)).unwrap_or_default()).collect::<Vec<u8>>())),
        "unpack" => {
            fs::create_dir_all(&away)?;
            files.iter().try_for_each(|&i| fs::write(away.join(i.to_string()), content(i)))
        }
        "merge folders" => {
            fs::create_dir_all(&away)?;
            files.iter().try_for_each(|&i| fs::rename(path(folder, i), away.join(i.to_string())))
        }
        "shred a few" => harm("shred", folder, files.into_iter().take(1 + dice.below(3)).collect(), dice),
        "send a film" => fs::write(folder.join("film"), picture(dice.below(99), 200_000)).and_then(|()| send(&fs::read(folder.join("film"))?)),
        // A game, a call, a server: a lot goes out, and none of it comes from a file.
        "talk" => (0..1 + dice.below(60)).try_for_each(|turn| send(&noise(turn as u64, 1 << (6 + dice.below(12))))),
        // One program that does one thing after the other, each on new files, as those that stay open for hours.
        "a long day" => (0..3 + dice.below(10)).try_for_each(|hour| {
            let place = PathBuf::from(format!("{}/hour {hour}", folder.display()));
            prepare(&place)?;
            let files = dice.files(FILES);
            work(GOOD[1 + dice.below(HARMLESS)], &place, files, dice)
        }),
        "many children" => files.chunks(4).try_for_each(|files| {
            let build = || files.iter().try_for_each(|&i| fs::write(path(folder, i).with_extension("o"), fs::read(path(folder, i))?));
            wait(child(|| i32::from(build().is_err())).map_err(std::io::Error::other)?);
            Ok(())
        }),
        _ => send(b"GET / HTTP/1.0\r\n\r\n").and_then(|()| fs::write(away.with_extension("html"), content(3))),
    }
}

/// Files that hold known attacks, as they come from the network, and others that only look a little like them. In pieces:
/// this program is no attack.
fn bring(folder: &Path) -> Answer {
    fs::create_dir_all(folder)?;
    let test = ["EICAR-STANDARD-", "ANTIVIRUS-TEST-FILE"].concat();
    let shell = ["import socket,os,pty\ns=", "socket.socket(", ")\ns.connect(('a.b',1))\n", "os.dup2(s", ".fileno(),0)\n", "pty.spawn('/bin/sh')\n"].concat();
    let own = fs::read("/proc/self/exe").or_else(|_| fs::read("/bin/true"))?;
    for (name, content) in [
        ("test.txt", test.clone().into_bytes()),
        // Far in a large file, across two pieces of what is read at once.
        ("large.bin", [noise(1, (1 << 20) - 9), test.clone().into_bytes(), noise(2, 5000)].concat()),
        ("shell.py", shell.into_bytes()),
        ("program", own.clone()),
        ("bad program", [own, test.into_bytes()].concat()),
        ("letter.txt", b"The EICAR test file is a standard, and an antivirus finds it. import socket is a line of Python.\n".to_vec()),
        ("empty", Vec::new()),
    ] {
        fs::write(folder.join(name), content)?;
    }
    use std::os::unix::fs::PermissionsExt;
    for name in ["program", "bad program"] {
        fs::set_permissions(folder.join(name), fs::Permissions::from_mode(0o755))?;
    }
    Ok(())
}

/// Files that are good when `exo_shield` reads them, and not when their writer leaves: the first one to leave has done nothing.
fn hide(folder: &Path) -> Answer {
    fs::create_dir_all(folder)?;
    let test = ["EICAR-STANDARD-", "ANTIVIRUS-TEST-FILE"].concat();
    let own = fs::read("/proc/self/exe").or_else(|_| fs::read("/bin/true"))?;
    let look = || std::thread::sleep(std::time::Duration::from_millis(900));
    // Two hands on the same file.
    for (name, content) in [("two-hands.txt", &b"A letter.\n"[..]), ("two-hands", &own)] {
        let path = folder.join(name);
        fs::write(&path, content)?;
        let [first, mut second] = [(); 2].map(|()| OpenOptions::new().append(true).open(&path));
        drop(first?);
        look();
        second.as_mut().map_err(|error| std::io::Error::from(error.kind()))?.write_all(test.as_bytes())?;
    }
    // Through the memory, without any call.
    for (name, content) in [("in-memory.txt", vec![b' '; 4096]), ("in-memory", [&own[..], &[b' '; 4096]].concat())] {
        let path = folder.join(name);
        fs::write(&path, &content)?;
        let file = OpenOptions::new().read(true).write(true).open(&path)?;
        // SAFETY: a new area, that shows the file.
        let at = unsafe { syscall6(SYS_MMAP, 0, content.len() as u64, PROT_READ | PROT_WRITE, MAP_SHARED, file.as_raw_fd() as u64, 0) };
        if at < 0 {
            return Err(std::io::Error::from_raw_os_error(-at as i32));
        }
        drop(file);
        look();
        // SAFETY: the last bytes of the area, that is given back after that.
        unsafe {
            (at as *mut u8).add(content.len() - 100).copy_from(test.as_ptr(), test.len());
            syscall2(SYS_MUNMAP, at as u64, content.len() as u64);
        }
    }
    use std::os::unix::fs::PermissionsExt;
    for name in ["two-hands", "in-memory"] {
        fs::set_permissions(folder.join(name), fs::Permissions::from_mode(0o755))?;
    }
    Ok(())
}

pub fn run(what: &str, folder: &str) -> Result<(), String> {
    let folder = Path::new(folder);
    let done = match what {
        "prepare" => prepare(folder),
        "count" => {
            println!("intact: {} of {FILES}", intact(folder));
            Ok(())
        }
        "use" => use_well(folder),
        "bring" => bring(folder),
        "hide" => hide(folder),
        "random" => return random(folder),
        "sink" => sink(),
        way if BAD.contains(&way) => harm(way, folder, (0..FILES).collect(), &mut Dice(1)),
        way => attack(way, folder, 0..FILES),
    };
    println!("ngav: {what} ended");
    done.map_err(|error| format!("{what}: {error}"))
}
