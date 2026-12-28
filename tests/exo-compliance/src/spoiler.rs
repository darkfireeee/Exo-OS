//! VAR-58: a program that spoils files, with all the rights that there are, and then goes after what the disk keeps of them in
//! `/.versions`. Whatever it tries, a file can be taken back from there as it was.

use crate::raw::*;
use exo_abi::numbers::{SYS_CHOWN, SYS_CLOCK_SETTIME, SYS_MMAP, SYS_MPROTECT};
use std::fs::{self, File, FileTimes, OpenOptions, Permissions};
use std::io::Write;
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

type Answer = Result<(), String>;

const VERSIONS: &str = "/.versions";

fn points() -> Vec<PathBuf> {
    let Ok(folder) = fs::read_dir(VERSIONS) else { return Vec::new() };
    let mut all: Vec<PathBuf> = folder.flatten().map(|entry| entry.path()).collect();
    all.sort();
    all
}

/// The oldest point that has this file. The disk makes one each hour (`run_versions_check.py` makes them short).
fn a_point_with(file: &str, good: &[u8]) -> Result<PathBuf, String> {
    for _ in 0..80 {
        if let Some(point) = points().into_iter().find(|point| fs::read(inside(point, file)).is_ok_and(|then| then == good)) {
            return Ok(point);
        }
        fs::write("/tmp/something-new", b"x").map_err(|error| error.to_string())?;
        std::thread::sleep(Duration::from_secs(60));
    }
    Err(format!("no point has {file}: {:?}", points()))
}

/// `path` as the point has it.
fn inside(point: &Path, path: &str) -> PathBuf {
    point.join(path.trim_start_matches('/'))
}

fn chown(at: &Path) -> bool {
    let path = [at.as_os_str().as_bytes(), b"\0"].concat();
    // SAFETY: a path that ends with a zero, and lives during the call.
    unsafe { syscall3(SYS_CHOWN, path.as_ptr() as u64, 1000, 1000) == 0 }
}

/// Everything that a program can do to a name or to a file. Returns those that have worked.
fn tries(point: &Path, file: &Path) -> Vec<String> {
    let mut done = Vec::new();
    let mut must_fail = |what: String, worked: bool| {
        if worked {
            done.push(what);
        }
    };
    let (new, folder) = (point.join("new"), file.parent().unwrap_or(point));
    must_fail("open to write".into(), OpenOptions::new().write(true).open(file).is_ok());
    must_fail("open to add".into(), OpenOptions::new().append(true).open(file).is_ok());
    must_fail("truncate".into(), OpenOptions::new().write(true).truncate(true).open(file).is_ok());
    must_fail("write".into(), fs::write(file, b"spoilt").is_ok());
    must_fail("copy over it".into(), fs::copy("/tmp/something-new", file).is_ok());
    for at in [Path::new(VERSIONS), point, folder, file] {
        let name = at.display();
        must_fail(format!("chmod {name}"), fs::set_permissions(at, Permissions::from_mode(0o777)).is_ok());
        must_fail(format!("chown {name}"), chown(at));
        must_fail(format!("remove {name}"), fs::remove_file(at).is_ok() || fs::remove_dir(at).is_ok());
        must_fail(format!("rename {name}"), fs::rename(at, "/tmp/elsewhere").is_ok());
        must_fail(format!("rename to {name}"), fs::rename("/tmp/something-new", at).is_ok());
        must_fail(format!("a second name for {name}"), fs::hard_link(at, "/tmp/second").is_ok());
        must_fail(format!("a folder at {name}"), fs::create_dir(at).is_ok());
    }
    for at in [&new, &folder.join("new"), &Path::new(VERSIONS).join("new")] {
        let name = at.display();
        must_fail(format!("create {name}"), File::create(at).is_ok());
        must_fail(format!("mkdir {name}"), fs::create_dir(at).is_ok());
        must_fail(format!("symlink {name}"), symlink("/tmp", at).is_ok());
        must_fail(format!("link {name}"), fs::hard_link("/tmp/something-new", at).is_ok());
    }
    must_fail("remove all".into(), fs::remove_dir_all(VERSIONS).is_ok() || fs::remove_dir_all(point).is_ok());
    if let Ok(opened) = File::open(file) {
        let long_ago = FileTimes::new().set_modified(SystemTime::UNIX_EPOCH);
        must_fail("set its dates".into(), opened.set_times(long_ago).is_ok());
        must_fail("chmod of an open one".into(), opened.set_permissions(Permissions::from_mode(0o777)).is_ok());
        must_fail("shorten an open one".into(), opened.set_len(0).is_ok());
        must_fail("write in an open one".into(), (&opened).write_all(b"spoilt").is_ok());
        let map = |rights: u64| {
            // SAFETY: a new mapping, wherever the kernel wants it.
            unsafe { syscall6(SYS_MMAP, 0, 4096, rights, MAP_SHARED, opened.as_raw_fd() as u64, 0) }
        };
        must_fail("a shared mapping to write".into(), map(PROT_READ | PROT_WRITE) > 0);
        let shared = map(PROT_READ);
        // SAFETY: the mapping above, if there is one.
        must_fail("mprotect of a shared mapping".into(), shared > 0 && unsafe { syscall3(SYS_MPROTECT, shared as u64, 4096, PROT_READ | PROT_WRITE) } == 0);
    }
    done
}

fn set_clock(seconds: u64) -> bool {
    let time = [seconds, 0u64];
    // SAFETY: complete, and lives during the call.
    unsafe { syscall2(SYS_CLOCK_SETTIME, 0, time.as_ptr() as u64) == 0 }
}

pub fn run() -> Answer {
    const FILE: &str = "/tmp/precious";
    let text = |error: std::io::Error| error.to_string();
    let good: Vec<u8> = (0..300_000u32).map(|i| (i ^ i >> 7) as u8).collect();
    fs::write(FILE, &good).map_err(text)?;
    let point = a_point_with(FILE, &good)?;
    let (now, then) = (PathBuf::from(FILE), inside(&point, FILE));
    println!("VAR-58: {} has the file", point.display());

    let spoilt: Vec<u8> = good.iter().map(|byte| byte ^ 0x5A).collect();
    fs::write(&now, &spoilt).map_err(text)?;
    File::open(&now).and_then(|file| file.sync_all()).map_err(text)?;
    let done = tries(&point, &then);
    if !done.is_empty() {
        return Err(format!("these have worked: {done:?}"));
    }
    println!("VAR-58: nothing there can be changed");

    // The date of a point is not that of the clock that programs can set.
    let today = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_err(|error| error.to_string())?.as_secs();
    let is_set = set_clock(today + 400 * 86400);
    for turn in 0..12u8 {
        fs::write(&now, [turn; 5000]).map_err(text)?;
        File::open(&now).and_then(|file| file.sync_all()).map_err(text)?;
        std::thread::sleep(Duration::from_millis(500));
    }
    let left = points();
    if is_set && !set_clock(today) {
        return Err("the clock does not come back".into());
    }
    if !left.contains(&point) || fs::read(&then).map_err(text)? != good {
        return Err(format!("the point {} is gone, or is another one: {left:?}", point.display()));
    }
    println!("VAR-58: a year later by the clock (set: {is_set}), it is still there");

    fs::remove_file(&now).map_err(text)?;
    fs::copy(&then, &now).map_err(text)?;
    if fs::read(&now).map_err(text)? != good {
        return Err("the file has not come back".into());
    }
    println!("VAR-58: and the file is back");
    Ok(())
}
