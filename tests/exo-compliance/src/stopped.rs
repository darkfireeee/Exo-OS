//! VAR-49: a program that is stopped does nothing more, whatever its threads do, and its parent is told once.

use crate::cores::{child, Shared};
use crate::raw::*;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

const SIGKILL: u64 = 9;
const SIGCONT: u64 = 18;
const SIGSTOP: u64 = 19;
const NOHANG: u64 = 1;
const UNTRACED: u64 = 2;
const CONTINUED: u64 = 8;
const THREADS: usize = 3;

/// What `wait4` says: who, and its status.
fn wait4(pid: i64, options: u64) -> (i64, i32) {
    let mut status = 0i32;
    // SAFETY: the kernel writes the status.
    let who = unsafe { syscall6(SYS_WAIT4, pid as u64, &raw mut status as u64, options, 0, 0, 0) };
    (who, status)
}

fn kill(pid: i64, signal: u64) {
    // SAFETY: only numbers.
    unsafe { syscall2(SYS_KILL, pid as u64, signal) };
}

fn is(what: &str, found: (i64, i32), expected: (i64, i32)) -> Result<(), String> {
    if found == expected { Ok(()) } else { Err(format!("{what}: {found:x?} instead of {expected:x?}")) }
}

fn work(counters: &'static [AtomicU64; THREADS]) -> i32 {
    let count = |i: usize| loop {
        counters[i].fetch_add(1, Ordering::Relaxed);
        // One of them never calls the kernel, one sleeps in it, one calls it without a pause.
        match i {
            0 => std::hint::spin_loop(),
            1 => std::thread::sleep(Duration::from_millis(1)),
            _ => std::thread::yield_now(),
        }
    };
    for i in 1..THREADS {
        std::thread::spawn(move || count(i));
    }
    count(0)
}

/// Whether each of the counters goes on.
fn moves(counters: &[AtomicU64; THREADS], pause: Duration) -> [bool; THREADS] {
    let before = counters.each_ref().map(|counter| counter.load(Ordering::Relaxed));
    std::thread::sleep(pause);
    std::array::from_fn(|i| counters[i].load(Ordering::Relaxed) != before[i])
}

fn until(counters: &[AtomicU64; THREADS], expected: bool) -> Result<(), String> {
    let end = Instant::now() + Duration::from_secs(5);
    while moves(counters, Duration::from_millis(100)) != [expected; THREADS] {
        if Instant::now() > end {
            return Err(format!("threads that go on: {:?}, all of them should be {expected}", moves(counters, Duration::from_millis(300))));
        }
    }
    Ok(())
}

/// Whoever waits for somebody that is not their child has an answer at once. A shell did it, and never came back.
fn nobody_waits_for_nobody() -> Result<(), String> {
    const ECHILD: i64 = -10;
    let shared = Shared::new()?;
    // Where it is, for the one that finds it too long.
    let step = |number: u64| shared.word(0).store(number, Ordering::Relaxed);
    let own = child(|| {
        let ended = match child(|| 0) {
            Ok(pid) => pid as i64,
            Err(_) => return 1,
        };
        // Another child is there all the time: it does not count.
        let Ok(other) = child(|| {
            std::thread::sleep(Duration::from_secs(8));
            0
        }) else {
            return 1;
        };
        step(1);
        if wait4(ended, 0).0 != ended {
            return 2;
        }
        step(2);
        for nobody in [ended, 1, i64::from(std::process::id()), 32_000, -ended, -32_000] {
            for options in [0, UNTRACED, NOHANG, CONTINUED] {
                if wait4(nobody, options).0 != ECHILD {
                    return 3;
                }
            }
        }
        step(3);
        kill(other as i64, SIGKILL);
        step(4);
        i32::from(wait4(-1, 0).0 != other as i64 || wait4(-1, 0).0 != ECHILD) * 4
    })? as i64;
    let end = Instant::now() + Duration::from_secs(6);
    loop {
        match wait4(own, NOHANG) {
            (0, _) if Instant::now() < end => std::thread::sleep(Duration::from_millis(20)),
            (0, _) => {
                kill(own, SIGKILL);
                wait4(own, 0);
                return Err(format!("it waits for ever, at step {}", shared.word(0).load(Ordering::Relaxed)));
            }
            (_, 0) => return Ok(()),
            other => return Err(format!("somebody that is not a child: {other:x?}")),
        }
    }
}

/// A program that is killed just before it goes to sleep dies at once, and not when it wakes up.
fn whoever_goes_to_sleep_still_dies() -> Result<(), String> {
    const SLEEP: Duration = Duration::from_secs(4);
    let shared = Shared::new()?;
    let slowest = (0..150u32).try_fold(Duration::ZERO, |slowest, turn| {
        let ready = shared.word(0);
        ready.store(0, Ordering::Release);
        let pid = child(|| {
            ready.store(1, Ordering::Release);
            // Each time a little later, around the moment when it falls asleep.
            (0..turn * 40).for_each(|_| std::hint::spin_loop());
            std::thread::sleep(SLEEP);
            0
        })? as i64;
        while ready.load(Ordering::Acquire) == 0 {
            std::hint::spin_loop();
        }
        let start = Instant::now();
        kill(pid, SIGKILL);
        wait4(pid, 0);
        Ok::<_, String>(slowest.max(start.elapsed()))
    })?;
    if slowest < SLEEP / 2 { Ok(()) } else { Err(format!("killed just before it sleeps, a program lives {slowest:?} more")) }
}

pub fn run() -> Result<(), String> {
    nobody_waits_for_nobody()?;
    whoever_goes_to_sleep_still_dies()?;
    let shared = Shared::new()?;
    // SAFETY: the first words of a page that lives as long as this program.
    let counters = unsafe { &*(&raw const *shared.word(0)).cast::<[AtomicU64; THREADS]>() };
    let pid = child(|| work(counters))? as i64;
    let done = stop_and_go_on(pid, counters);
    kill(pid, SIGKILL);
    let end = wait4(pid, 0);
    done?;
    // Stopped or not, it ends.
    if end.0 == pid && end.1 & 0x7F == SIGKILL as i32 { Ok(()) } else { Err(format!("its end: {end:x?}")) }
}

fn stop_and_go_on(pid: i64, counters: &[AtomicU64; THREADS]) -> Result<(), String> {
    until(counters, true)?;
    is("nothing to say", wait4(pid, NOHANG | UNTRACED | CONTINUED), (0, 0))?;
    for _ in 0..20 {
        kill(pid, SIGSTOP);
        is("stopped", wait4(pid, UNTRACED), (pid, 0x137F))?;
        is("told once", wait4(pid, NOHANG | UNTRACED | CONTINUED), (0, 0))?;
        until(counters, false)?;
        kill(pid, SIGCONT);
        is("goes on", wait4(pid, CONTINUED), (pid, 0xFFFF))?;
        until(counters, true)?;
    }
    // Only who asks for it is told.
    kill(pid, SIGSTOP);
    until(counters, false)?;
    is("not asked", wait4(pid, NOHANG), (0, 0))?;
    is("asked", wait4(pid, NOHANG | UNTRACED), (pid, 0x137F))
}
