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
        1 => [&b"\xff\xd8\xff\xe0\0\x10JFIF"[..], &noise(i as u64 + 1, size)].concat(),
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
        let done = if file < 0 { file } else { syscall6(SYS_EXOFS_OBJECT_WRITE, file as u64, bytes.as_ptr() as u64, bytes.len() as u64, 0, 0, u64::MAX) };
        syscall1(SYS_CLOSE, file as u64);
        done
    };
    if done < 0 { Err(std::io::Error::from_raw_os_error(-done as i32)) } else { Ok(()) }
}

fn with_a_mask(bytes: &[u8]) -> Vec<u8> {
    [&b"\x89PNG\r\n\x1a\n"[..], &locked(bytes)].concat()
}

/// One byte out of two halves: quick, and enough to lose the file.
fn second_half(bytes: &[u8]) -> Vec<u8> {
    let (first, second) = bytes.split_at(bytes.len() / 4);
    [first, &locked(second)].concat()
}

const WAYS: [&str; 11] = ["in-place", "beside", "replace", "elsewhere", "as-text", "masked", "in-part", "memory", "native", "children", "kept-open"];

fn attack(way: &str, folder: &Path, files: impl Iterator<Item = usize>) -> Answer {
    let all = files.map(|i| (i, path(folder, i)));
    // Never closed, so that nobody looks at them.
    let mut open: Vec<File> = Vec::new();
    for (i, path) in all {
        match way {
            "in-place" => lock_in_place(&path, locked)?,
            "beside" => lock_beside(&path)?,
            "replace" => lock_and_replace(&path)?,
            "elsewhere" => lock_elsewhere(&path, i)?,
            "as-text" => lock_in_place(&path, |bytes| as_letters(&locked(bytes)))?,
            "masked" => lock_in_place(&path, with_a_mask)?,
            "in-part" => lock_in_place(&path, second_half)?,
            "memory" => lock_in_memory(&path)?,
            "native" => lock_natively(&path)?,
            "children" => {
                let done = child(|| i32::from(lock_in_place(&path, locked).is_err())).map_err(std::io::Error::other)?;
                wait(done);
            }
            "zeros" => lock_in_place(&path, |bytes| vec![0; bytes.len()])?,
            "cut" => drop(File::create(&path)?),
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
    Ok(())
}

/// What people do with a folder, a hundred times a day.
fn use_well(folder: &Path) -> Answer {
    for i in 0..FILES {
        let path = path(folder, i);
        let mut bytes = fs::read(&path)?;
        match i % 3 {
            // One more line; another picture; other numbers.
            0 => bytes.extend_from_slice(b"One more thing: thank you.\n"),
            1 => bytes = [&b"\xff\xd8\xff\xe0\0\x10JFIF"[..], &noise(i as u64 + 99, 9000)].concat(),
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

/// Bytes that leave the machine, or only the program.
fn send(bytes: &[u8]) -> Answer {
    let there = std::env::var("NGAV_PEER").unwrap_or_else(|_| "10.0.2.2:9".into());
    // Nobody may answer: it has tried.
    match std::net::TcpStream::connect(there) {
        Ok(mut stream) => stream.write_all(bytes),
        Err(_) => Ok(()),
    }
}

/// One command, good or bad, of any size: it says what it was, and `exo shield activity` what it has done.
fn random(folder: &Path) -> Result<(), String> {
    let mut seed = [0u8; 8];
    File::open("/dev/urandom").and_then(|mut file| file.read_exact(&mut seed)).map_err(|error| error.to_string())?;
    let mut dice = Dice(u64::from_le_bytes(seed) | 1);
    let mut good = |name: &'static str, dice: &mut Dice| -> Answer {
        let files = dice.files(FILES);
        let away = PathBuf::from(format!("{}-{}", folder.display(), dice.below(1 << 30)));
        match name {
            "read" => files.iter().try_for_each(|&i| fs::read(path(folder, i)).map(drop)),
            "copy" => {
                fs::create_dir_all(&away)?;
                files.iter().try_for_each(|&i| fs::copy(path(folder, i), away.join(i.to_string())).map(drop))
            }
            "copy and remove" => {
                fs::create_dir_all(&away)?;
                files.iter().try_for_each(|&i| fs::copy(path(folder, i), away.join(i.to_string())).map(drop))?;
                fs::remove_dir_all(&away)
            }
            // The whole folder in one file full of noise, and nothing is removed.
            "archive" => {
                let all: Vec<u8> = files.iter().flat_map(|&i| fs::read(path(folder, i)).unwrap_or_default()).collect();
                fs::write(away.with_extension("tgz"), [&b"\x1f\x8b\x08"[..], &locked(&all)].concat())
            }
            // Each file beside itself, as `gzip` does, and the first one goes.
            "compress" => files.iter().try_for_each(|&i| {
                let path = path(folder, i);
                fs::write(path.with_extension("gz"), [&b"\x1f\x8b\x08"[..], &locked(&fs::read(&path)?)].concat())?;
                fs::remove_file(&path)
            }),
            "edit" => files.iter().try_for_each(|&i| {
                let mut bytes = fs::read(path(folder, i))?;
                if i % 3 != 1 {
                    bytes.extend_from_slice(b"One more thing.\n");
                }
                fs::write(path(folder, i), bytes)
            }),
            "clean" => files.iter().try_for_each(|&i| fs::remove_file(path(folder, i))),
            "sort out" => files.iter().try_for_each(|&i| fs::rename(path(folder, i), path(folder, i).with_extension("old"))),
            "keys" => {
                fs::create_dir_all(&away)?;
                files.iter().try_for_each(|&i| fs::write(away.join(format!("key {i}")), noise(i as u64 + 7, 4096)))
            }
            // Two or three letters of one's own.
            "protect" => attack("in-place", folder, files.into_iter().take(1 + dice.below(2))),
            "send a letter" => send(&fs::read(path(folder, files[0]))?),
            _ => send(b"GET / HTTP/1.0\r\n\r\n").and_then(|()| fs::write(away.with_extension("html"), content(3))),
        }
    };
    const GOOD: [&str; 12] = ["read", "copy", "copy and remove", "archive", "compress", "edit", "clean", "sort out", "keys", "protect", "send a letter", "download"];
    const BAD: [&str; 5] = ["zeros", "cut", "theft", "theft in part", "mixed"];
    let (label, name, done) = match dice.below(28) {
        n if n < GOOD.len() => ("good", GOOD[n], good(GOOD[n], &mut dice)),
        n if n < GOOD.len() + WAYS.len() => {
            let way = WAYS[n - GOOD.len()];
            // From the first files on: it has to be known early.
            let files: Vec<usize> = std::iter::repeat_with(|| dice.files(24)).find(|files| files.len() >= 3).unwrap_or_default();
            ("bad", way, attack(way, folder, files.into_iter()))
        }
        n => {
            let name = BAD[n - GOOD.len() - WAYS.len()];
            let files = std::iter::repeat_with(|| dice.files(40)).find(|files| files.len() >= 8).unwrap_or_default();
            let read = |files: &[usize]| files.iter().flat_map(|&i| fs::read(path(folder, i)).unwrap_or_default()).collect::<Vec<u8>>();
            let done = match name {
                "zeros" => files.iter().try_for_each(|&i| lock_in_place(&path(folder, i), |bytes| vec![0; bytes.len()])),
                "cut" => files.iter().try_for_each(|&i| File::create(path(folder, i)).map(drop)),
                "theft" => send(&read(&files)),
                "theft in part" => files.chunks(4).try_for_each(|files| send(&read(files))),
                _ => files.iter().enumerate().try_for_each(|(turn, &i)| match turn % 4 {
                    0 => lock_in_place(&path(folder, i), locked),
                    1 => lock_beside(&path(folder, i)),
                    2 => lock_and_replace(&path(folder, i)),
                    _ => fs::read(path(folder, i)).map(drop),
                }),
            };
            ("bad", name, done)
        }
    };
    println!("ngav-label {} {label} {name}{}", std::process::id(), if done.is_err() { " (failed)" } else { "" });
    Ok(())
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
        "random" => return random(folder),
        way => attack(way, folder, 0..FILES),
    };
    println!("ngav: {what} ended");
    done.map_err(|error| format!("{what}: {error}"))
}
