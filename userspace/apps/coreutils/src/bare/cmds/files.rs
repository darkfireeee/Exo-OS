//! `cp`, `mv`, `mkdir`, `rm` and `rmdir`: the only ones, the shell has none of its own.

extern crate alloc;

use crate::bare::types::*;
use crate::bare::util::*;
use alloc::vec::Vec;
use exo_syscall_abi as syscall;
use exo_syscall_abi::{EEXIST, EINVAL, ENOENT, ENOTDIR};

const COPY_SIZE: usize = 64 * 1024;
/// Directories inside of each other. Each one takes memory of the stack.
const DEPTH_MAX: usize = 128;

type Result<T> = core::result::Result<T, i64>;

/// A path as the kernel wants it, with a zero at the end.
struct Path(Vec<u8>);

impl Path {
    fn new(path: &[u8]) -> Self {
        let end = path.iter().rposition(|&byte| byte != b'/').map_or(1.min(path.len()), |last| last + 1);
        let mut bytes = Vec::with_capacity(end + 1);
        bytes.extend_from_slice(&path[..end]);
        bytes.push(0);
        Self(bytes)
    }

    fn bytes(&self) -> &[u8] {
        &self.0[..self.0.len() - 1]
    }

    fn join(&self, name: &[u8]) -> Self {
        let slash: &[u8] = if self.bytes().ends_with(b"/") { b"" } else { b"/" };
        Self([self.bytes(), slash, name, b"\0"].concat())
    }

    /// Last name of the path. `None` for one that has no name of its own, such as `.` and `/`.
    fn name(&self) -> Option<&[u8]> {
        let name = self.bytes().rsplit(|&byte| byte == b'/').next()?;
        (!matches!(name, b"" | b"." | b"..")).then_some(name)
    }

    /// `number(path, second)`.
    fn call(&self, number: u64, second: u64) -> Result<u64> {
        // SAFETY: the path ends with a zero, and lives through the call.
        result(unsafe { syscall::syscall2(number, self.0.as_ptr() as u64, second) })
    }

    fn stat(&self) -> Result<LinuxStat> {
        let mut stat = LinuxStat::default();
        self.call(syscall::SYS_STAT, &raw mut stat as u64).map(|_| stat)
    }

    fn is_directory(&self) -> bool {
        self.stat().is_ok_and(|stat| is_dir_mode(stat.st_mode))
    }

    fn open(&self, flags: u64, rights: u32) -> Result<File> {
        // SAFETY: as in `call`.
        result(unsafe { syscall::syscall4(syscall::SYS_OPENAT, AT_FDCWD, self.0.as_ptr() as u64, flags, rights.into()) }).map(File)
    }

    /// Names in the directory. All of them first: what follows may change it.
    fn names(&self) -> Result<Vec<Vec<u8>>> {
        let (file, mut buffer, mut names) = (self.open(syscall::O_RDONLY, 0)?, alloc::vec![0u8; COPY_SIZE], Vec::new());
        loop {
            let size = file.call(syscall::SYS_GETDENTS64, buffer.as_mut_ptr() as u64, buffer.len())?;
            let mut rest = buffer.get(..size).ok_or(EINVAL)?;
            if rest.is_empty() {
                return Ok(names);
            }
            while rest.len() > DIRENT64_HEADER_SIZE {
                let length = usize::from(u16::from_le_bytes([rest[16], rest[17]]));
                let name = rest.get(DIRENT64_HEADER_SIZE..length).ok_or(EINVAL)?;
                let name = name.split(|&byte| byte == 0).next().unwrap_or_default();
                if !matches!(name, b"" | b"." | b"..") {
                    names.push(name.to_vec());
                }
                rest = &rest[length..];
            }
        }
    }
}

fn result(value: i64) -> Result<u64> {
    u64::try_from(value).map_err(|_| value)
}

struct File(u64);

impl File {
    fn call(&self, number: u64, address: u64, size: usize) -> Result<usize> {
        // SAFETY: callers give memory of theirs, of `size` bytes.
        result(unsafe { syscall::syscall3(number, self.0, address, size as u64) }).map(|done| done as usize)
    }
}

impl Drop for File {
    fn drop(&mut self) {
        close(self.0 as i64);
    }
}

/// Says what went wrong, and with which file. Returns `false`.
fn failed(command: &[u8], path: &Path, error: i64) -> bool {
    print_errno(&[command, b": ", path.bytes()].concat(), error);
    false
}

/// What to do, once the options are known.
struct Words<'a> {
    options: Vec<u8>,
    paths: Vec<&'a [u8]>,
}

/// `None`, once it has been said, for an option that is not in `known`: it is not the name of a file.
fn words<'a>(command: &[u8], args: &Args<'a>, known: &[u8], at_least: usize) -> Option<Words<'a>> {
    let mut words = Words { options: Vec::new(), paths: Vec::new() };
    let mut only_paths = false;
    for word in (1..args.len()).map(|index| args.get(index)) {
        if only_paths || word.len() < 2 || word[0] != b'-' {
            words.paths.push(word);
        } else if word == b"--" {
            only_paths = true;
        } else if let Some(&option) = word[1..].iter().find(|option| !known.contains(option)) {
            write_all(STDERR, &[command, b": unknown option -", &[option], b"\n"].concat());
            return None;
        } else {
            words.options.extend_from_slice(&word[1..]);
        }
    }
    if words.paths.len() < at_least || words.paths.contains(&b"".as_slice()) {
        write_all(STDERR, &[command, b": missing path\n"].concat());
        return None;
    }
    Some(words)
}

/// Whether it went well. If not, it is said.
fn done<T>(result: Result<T>, command: &[u8], path: &Path) -> bool {
    result.map_or_else(|error| failed(command, path, error), |_| true)
}

fn exit_code(is_done: bool) -> i32 {
    i32::from(!is_done)
}

// ── Copies ───────────────────────────────────────────────────────────────────

fn copy_file(from: &Path, to: &Path, rights: u32) -> Result<()> {
    let source = from.open(syscall::O_RDONLY, 0)?;
    let target = to.open(syscall::O_CREAT | syscall::O_WRONLY | syscall::O_TRUNC, rights & 0o777)?;
    let mut buffer = alloc::vec![0u8; COPY_SIZE];
    let copied = (|| loop {
        let size = source.call(syscall::SYS_READ, buffer.as_mut_ptr() as u64, buffer.len())?;
        if size == 0 {
            return Ok(());
        }
        let written = write_fd_all(target.0, buffer.get(..size).ok_or(EINVAL)?);
        if written < 0 {
            return Err(written);
        }
    })();
    drop(target);
    if copied.is_err() {
        // Half a file must not be taken for the whole one.
        let _ = to.call(syscall::SYS_UNLINK, 0);
    }
    copied
}

/// Which file it is, whatever its path.
fn identity(stat: &LinuxStat) -> (u64, u64) {
    (stat.st_dev, stat.st_ino)
}

struct Copy<'a> {
    command: &'a [u8],
    with_directories: bool,
    /// The first directory that was made. Met on the way, it is in the one that is copied: this would never end.
    made: Option<(u64, u64)>,
}

impl Copy<'_> {
    fn say(&self, words: &[&[u8]]) -> bool {
        write_all(STDERR, &[self.command, b": ", &words.concat(), b"\n"].concat());
        false
    }

    /// Copies a file, or a directory with all that it has. Goes on after an error: `false` at the end.
    fn run(&mut self, from: &Path, to: &Path, depth: usize) -> bool {
        let source = match from.stat() {
            Ok(stat) => stat,
            Err(error) => return failed(self.command, from, error),
        };
        if self.made == Some(identity(&source)) {
            return self.say(&[from.bytes(), b" cannot go into itself"]);
        }
        let target = to.stat().ok();
        if target.as_ref().is_some_and(|target| identity(target) == identity(&source)) {
            return self.say(&[from.bytes(), b" and ", to.bytes(), b" are the same file"]);
        }
        if !is_dir_mode(source.st_mode) {
            return done(copy_file(from, to, source.st_mode), self.command, from);
        }
        if !self.with_directories {
            return self.say(&[from.bytes(), b" is a directory: -r copies it"]);
        }
        let names = match from.names() {
            Ok(names) if depth < DEPTH_MAX => names,
            Ok(_) => return failed(self.command, from, syscall::ELOOP),
            Err(error) => return failed(self.command, from, error),
        };
        match (to.call(syscall::SYS_MKDIR, 0o755), &target) {
            (Ok(_), _) => self.made = self.made.or(to.stat().ok().as_ref().map(identity)),
            (Err(EEXIST), Some(target)) if is_dir_mode(target.st_mode) => {}
            (Err(error), _) => return failed(self.command, to, error),
        }
        let mut is_done = true;
        for name in names {
            is_done &= self.run(&from.join(&name), &to.join(&name), depth + 1);
        }
        is_done
    }
}

/// Runs `one(from, to)` for each path but the last one, which is a directory if there are several.
fn to_last(command: &[u8], paths: &[&[u8]], mut one: impl FnMut(&Path, &Path) -> bool) -> i32 {
    let Some((last, sources)) = paths.split_last() else { return 1 };
    let target = Path::new(last);
    let into = target.is_directory();
    if !into && (sources.len() > 1 || last.ends_with(b"/") && !Path::new(sources[0]).is_directory()) {
        failed(command, &target, ENOTDIR);
        return 1;
    }
    let mut is_done = true;
    for source in sources {
        let from = Path::new(source);
        let to = match from.name() {
            Some(name) if into => target.join(name),
            _ => Path::new(last),
        };
        is_done &= one(&from, &to);
    }
    exit_code(is_done)
}

pub fn cmd_cp(args: &Args) -> i32 {
    let Some(words) = words(b"cp", args, b"rRafp", 2) else { return 2 };
    let with_directories = words.options.iter().any(|option| b"rRa".contains(option));
    to_last(b"cp", &words.paths, |from, to| Copy { command: b"cp", with_directories, made: None }.run(from, to, 0))
}

pub fn cmd_mv(args: &Args) -> i32 {
    let Some(words) = words(b"mv", args, b"f", 2) else { return 2 };
    to_last(b"mv", &words.paths, |from, to| match from.call(syscall::SYS_RENAME, to.0.as_ptr() as u64) {
        Ok(_) => true,
        // Another disk.
        Err(EXDEV) => {
            Copy { command: b"mv", with_directories: true, made: None }.run(from, to, 0) && remove(b"mv", from, true, false, 0)
        }
        Err(error) => failed(b"mv", from, error),
    })
}

// ── Directories ──────────────────────────────────────────────────────────────

pub fn cmd_mkdir(args: &Args) -> i32 {
    let Some(words) = words(b"mkdir", args, b"p", 1) else { return 2 };
    let mut is_done = true;
    for path in &words.paths {
        let path = Path::new(path);
        if words.options.contains(&b'p') {
            for end in (1..path.bytes().len()).filter(|&at| path.bytes()[at] == b'/') {
                // If one cannot be made, neither can the last one, and that is said below.
                let _ = Path::new(&path.bytes()[..end]).call(syscall::SYS_MKDIR, 0o755);
            }
        }
        is_done &= match path.call(syscall::SYS_MKDIR, 0o755) {
            Err(EEXIST) if words.options.contains(&b'p') && path.is_directory() => true,
            Err(error) => failed(b"mkdir", &path, error),
            Ok(_) => true,
        };
    }
    exit_code(is_done)
}

pub fn cmd_rmdir(args: &Args) -> i32 {
    let Some(words) = words(b"rmdir", args, b"", 1) else { return 2 };
    let mut is_done = true;
    for path in words.paths.iter().map(|path| Path::new(path)) {
        is_done &= done(path.call(syscall::SYS_RMDIR, 0), b"rmdir", &path);
    }
    exit_code(is_done)
}

fn remove(command: &[u8], path: &Path, with_directories: bool, may_be_missing: bool, depth: usize) -> bool {
    // First as a file: a link to a directory is not the directory.
    let error = match path.call(syscall::SYS_UNLINK, 0) {
        Ok(_) => return true,
        Err(error) => error,
    };
    if error == ENOENT && may_be_missing {
        return true;
    }
    if !with_directories || !path.is_directory() || depth >= DEPTH_MAX {
        return failed(command, path, error);
    }
    let names = match path.names() {
        Ok(names) => names,
        Err(error) => return failed(command, path, error),
    };
    let mut is_done = true;
    for name in names {
        is_done &= remove(command, &path.join(&name), true, true, depth + 1);
    }
    is_done && done(path.call(syscall::SYS_RMDIR, 0), command, path)
}

pub fn cmd_rm(args: &Args) -> i32 {
    // `rm -f` without a file is right: there is nothing to remove.
    let is_forced = (1..args.len()).any(|index| args.get(index).starts_with(b"-") && args.get(index).contains(&b'f'));
    let Some(words) = words(b"rm", args, b"rRf", usize::from(!is_forced)) else { return 2 };
    let with_directories = words.options.iter().any(|option| b"rR".contains(option));
    let mut is_done = true;
    for path in words.paths.iter().map(|path| Path::new(path)) {
        if path.name().is_none() {
            write_all(STDERR, &[b"rm: refused: ", path.bytes(), b"\n"].concat());
            is_done = false;
            continue;
        }
        is_done &= remove(b"rm", &path, with_directories, words.options.contains(&b'f'), 0);
    }
    exit_code(is_done)
}
