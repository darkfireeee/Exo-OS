//! VAR-55: one call that works for seconds. The machine goes on meanwhile, and the program can be stopped.

use crate::cores::{call, child, wait, Shared, SIGKILL};
use crate::raw::*;
use exo_abi::numbers::*;
use std::sync::atomic::Ordering::{Acquire, Release, SeqCst};
use std::time::{Duration, Instant};

const MIB: u64 = 1 << 20;
const MAP_PRIVATE: u64 = 2;
const WNOHANG: u64 = 1;
/// Two for each processor: one that computes, and one that asks the kernel something again and again.
const OTHERS: usize = 8;

// Words of the shared memory.
const READY: usize = 200;
const STOP: usize = 201;
const LONGEST: usize = 210;

fn new_memory(len: u64, flags: u64) -> Result<u64, String> {
    // SAFETY: a new mapping, that nothing else uses.
    let at = unsafe { syscall6(SYS_MMAP, 0, len, PROT_READ | PROT_WRITE, flags | MAP_ANONYMOUS, u64::MAX, 0) };
    if at > 0 { Ok(at as u64) } else { Err(format!("mmap of {} MiB: {at}", len / MIB)) }
}

fn open(path: &std::ffi::CStr, flags: u64) -> Result<u64, String> {
    let fd = call(SYS_OPEN, path.as_ptr() as u64, flags, 0o600);
    u64::try_from(fd).map_err(|_| format!("{path:?}: {fd}"))
}

/// Three times if needed: a busy computer may stop everybody by itself.
fn others_go_on(name: &str, shared: &Shared, mut call_it: impl FnMut() -> Result<(), String>) -> Result<(), String> {
    for _ in 0..2 {
        if try_once(name, shared, &mut call_it)?.is_ok() {
            return Ok(());
        }
    }
    try_once(name, shared, &mut call_it)?
}

/// Makes the call while the others count how long nothing happens for them. The inner answer is about them.
fn try_once(name: &str, shared: &Shared, call_it: &mut impl FnMut() -> Result<(), String>) -> Result<Result<(), String>, String> {
    for i in READY..LONGEST + OTHERS {
        shared.word(i).store(0, Release);
    }
    let others = (0..OTHERS)
        .map(|i| {
            child(|| {
                shared.word(READY).fetch_add(1, SeqCst);
                let mut last = Instant::now();
                while shared.word(STOP).load(Acquire) == 0 {
                    if i % 2 == 0 {
                        std::thread::sleep(Duration::from_micros(100));
                    }
                    let now = Instant::now();
                    shared.word(LONGEST + i).fetch_max((now - last).as_millis() as u64, SeqCst);
                    last = now;
                }
                0
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    while shared.word(READY).load(Acquire) < OTHERS as u64 {
        std::thread::sleep(Duration::from_millis(10));
    }
    let longest = || (0..OTHERS).map(|i| shared.word(LONGEST + i).swap(0, SeqCst)).max().unwrap_or(0);
    std::thread::sleep(Duration::from_millis(300));
    longest();
    let began = Instant::now();
    let done = call_it();
    let took = began.elapsed().as_millis() as u64;
    std::thread::sleep(Duration::from_millis(50));
    let waited = longest();
    shared.word(STOP).store(1, Release);
    others.into_iter().for_each(|pid| {
        wait(pid);
    });
    done?;
    exo_log_line(&format!("VAR-55: {name}: {took} ms, the others wait {waited} ms at most"));
    // Less is what a turn may last on a slow machine.
    let is_held = waited > 200 && waited > took / 2;
    Ok(if is_held { Err(format!("{name}: the others wait {waited} ms of its {took}")) } else { Ok(()) })
}

/// A call that would last for hours, all of it in the same megabyte.
fn endless(path: &std::ffi::CStr) -> Result<i32, String> {
    let (from, buffer) = (open(path, 0)?, new_memory(MIB, MAP_PRIVATE)?);
    let pieces = [[buffer, MIB]; 1024];
    loop {
        call(SYS_READV, from, pieces.as_ptr() as u64, pieces.len() as u64);
    }
}

fn can_be_stopped(path: &std::ffi::CStr) -> Result<(), String> {
    let pid = child(|| endless(path).unwrap_or(1))?;
    std::thread::sleep(Duration::from_millis(300));
    call(SYS_KILL, pid, SIGKILL, 0);
    let (began, mut status) = (Instant::now(), 0i32);
    while began.elapsed() < Duration::from_secs(3) {
        if call(SYS_WAIT4, pid, &mut status as *mut _ as u64, WNOHANG) == pid as i64 {
            return if status as u64 & 0x7F == SIGKILL { Ok(()) } else { Err(format!("{path:?}: status {status:#x}")) };
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    // It ends some day.
    wait(pid);
    Err(format!("a program that reads {path:?} is still there {:?} after SIGKILL", began.elapsed()))
}

pub fn run() -> Result<(), String> {
    let shared = Shared::new()?;
    let buffer = new_memory(MIB, MAP_PRIVATE)?;
    for (path, count) in [(c"/dev/zero", 256), (c"/dev/urandom", 32)] {
        let from = open(path, 0)?;
        let pieces = vec![[buffer, MIB]; count];
        others_go_on(&format!("{count} MiB of {path:?}"), &shared, || {
            let read = call(SYS_READV, from, pieces.as_ptr() as u64, count as u64);
            if read == (count as u64 * MIB) as i64 { Ok(()) } else { Err(format!("{path:?}: {read}")) }
        })?;
        call(SYS_CLOSE, from, 0, 0);
        can_be_stopped(path)?;
    }

    // Memory that goes: by a call, with its last owner, and with a program.
    const MUCH: u64 = 384 * MIB;
    let touch = |at: u64| {
        for page in (at..at + MUCH).step_by(4096) {
            // SAFETY: inside the mapping that the caller has just made.
            unsafe { (page as *mut u8).write_volatile(1) };
        }
    };
    for (name, kind) in [("munmap", MAP_PRIVATE), ("munmap of shared memory", MAP_SHARED), ("the end of a program", 0)] {
        others_go_on(name, &shared, || {
            let owner = child(|| match new_memory(MUCH, if kind == 0 { MAP_PRIVATE } else { kind }) {
                Ok(at) => {
                    touch(at);
                    if kind == 0 { 0 } else { i32::from(call(SYS_MUNMAP, at, MUCH, 0) != 0) }
                }
                Err(_) => 1,
            })?;
            if wait(owner) == 0 { Ok(()) } else { Err(format!("{name}: failed")) }
        })?;
    }

    // A program that starts, as large as one can be. The kernel reads all of it, and takes its fingerprint. Never the same one twice:
    // it would remember it.
    const PROGRAM: &str = "/home/var55-program";
    let mut version = 0u8;
    let started = others_go_on("the start of a large program", &shared, || {
        use std::os::unix::fs::PermissionsExt;
        let text = |error: std::io::Error| format!("{PROGRAM}: {error}");
        version += 1;
        let mut bytes = std::fs::read("/bin/true").map_err(text)?;
        bytes.resize(15 * MIB as usize, version);
        std::fs::write(PROGRAM, &bytes).map_err(text)?;
        std::fs::set_permissions(PROGRAM, std::fs::Permissions::from_mode(0o755)).map_err(text)?;
        let status = std::process::Command::new(PROGRAM).status().map_err(text)?;
        if status.success() { Ok(()) } else { Err(format!("{PROGRAM}: {status}")) }
    });
    let _ = std::fs::remove_file(PROGRAM);
    started?;

    // A file that is saved.
    let file = open(c"/tmp/long-call", 0o1102)?;
    let content = new_memory(8 * MIB, MAP_PRIVATE)?;
    let saved = others_go_on("fsync", &shared, || {
        call(SYS_LSEEK, file, 0, 0);
        match (call(SYS_WRITE, file, content, 8 * MIB), call(SYS_FSYNC, file, 0, 0)) {
            (written, 0) if written == 8 * MIB as i64 => Ok(()),
            (written, status) => Err(format!("write {written}, fsync {status}")),
        }
    });
    call(SYS_CLOSE, file, 0, 0);
    call(SYS_UNLINKAT, -100i64 as u64, c"/tmp/long-call".as_ptr() as u64, 0);
    saved
}
