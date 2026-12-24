//! Threads of one program that run at the same time on several processors.
//!
//! What one of them changes in the memory of the program (`munmap`, `mprotect`, a page copied after
//! `fork`) must be true at once for the others, that never enter the kernel here.

use crate::raw::*;
use exo_abi::numbers::*;
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Barrier, Condvar, Mutex};
use std::time::{Duration, Instant};

const PAGE: u64 = 4096;
const MAP_FIXED_NEW: u64 = MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED;
const SIGSEGV: u64 = 11;
const LIMIT: Duration = Duration::from_secs(30);

fn call(nr: u64, a: u64, b: u64, c: u64) -> i64 {
    // SAFETY: the kernel checks every pointer.
    unsafe { syscall4(nr, a, b, c, 0) }
}

fn map(at: u64, flags: u64) -> Result<u64, String> {
    // SAFETY: a new mapping, or one that replaces a page of this file.
    let got = unsafe { syscall6(SYS_MMAP, at, PAGE, PROT_READ | PROT_WRITE, flags, u64::MAX, 0) };
    if got < 0 { Err(format!("mmap: {got}")) } else { Ok(got as u64) }
}

fn word(at: u64) -> &'static AtomicU64 {
    // SAFETY: an aligned address in a page that this file maps. The tests that remove it handle SIGSEGV.
    unsafe { &*(at as *const AtomicU64) }
}

fn processor() -> u32 {
    let mut cpu = u32::MAX;
    call(SYS_GETCPU, &mut cpu as *mut _ as u64, 0, 0);
    cpu
}

/// True when `done` becomes true in time, without entering the kernel.
fn spin(done: impl Fn() -> bool) -> bool {
    let began = Instant::now();
    loop {
        for _ in 0..1000 {
            if done() {
                return true;
            }
            std::hint::spin_loop();
        }
        if began.elapsed() > LIMIT {
            return false;
        }
    }
}

/// Two threads answer each other without the kernel. On one processor, this would take minutes.
fn at_the_same_time() -> Result<(), String> {
    const ROUNDS: u64 = 20_000;
    let turn = AtomicU64::new(0);
    let began = Instant::now();
    let cpus = std::thread::scope(|scope| {
        let play = |mine: u64| {
            let ok = (0..ROUNDS).all(|round| spin(|| turn.load(Ordering::Acquire) == 2 * round + mine) && {
                turn.fetch_add(1, Ordering::AcqRel);
                true
            });
            (ok, processor())
        };
        let other = scope.spawn(move || play(1));
        (play(0), other.join())
    });
    match cpus {
        ((true, a), Ok((true, b))) if a != b && began.elapsed() < Duration::from_secs(20) => Ok(()),
        cpus => Err(format!("two threads: {cpus:?} in {:?}", began.elapsed())),
    }
}

/// What the standard library promises, with real contention.
fn locks_and_channels() -> Result<(), String> {
    let (count, locked, both) = (AtomicU64::new(0), Mutex::new((0u64, 0u64)), Condvar::new());
    let start = Barrier::new(6);
    std::thread::scope(|scope| {
        for _ in 0..6 {
            scope.spawn(|| {
                start.wait();
                for _ in 0..20_000 {
                    count.fetch_add(1, Ordering::Relaxed);
                    let mut pair = locked.lock().unwrap();
                    pair.0 += 1;
                    // Seen by nobody: always even with the other one again.
                    pair.1 += 1;
                    assert_eq!(pair.0, pair.1);
                }
                both.notify_all();
            });
        }
        let mut pair = locked.lock().unwrap();
        while pair.0 < 120_000 {
            pair = both.wait_timeout(pair, Duration::from_millis(100)).unwrap().0;
        }
    });
    let totals = (count.into_inner(), locked.into_inner().unwrap());
    if totals != (120_000, (120_000, 120_000)) {
        return Err(format!("counters: {totals:?}"));
    }
    let ((there, from_here), (back, from_there)) = (mpsc::channel(), mpsc::channel());
    std::thread::scope(|scope| {
        scope.spawn(move || from_here.iter().try_for_each(|n: u64| back.send(n + 1)));
        for n in 0..5_000 {
            there.send(n).map_err(|e| e.to_string())?;
            match from_there.recv_timeout(LIMIT) {
                Ok(got) if got == n + 1 => {}
                got => return Err(format!("channel: {got:?} for {n}")),
            }
        }
        drop(there);
        Ok(())
    })
}

/// After `fork`, the first write copies the page: the other threads must read the copy.
fn copies_are_seen() -> Result<(), String> {
    let at = map(0, MAP_PRIVATE | MAP_ANONYMOUS)?;
    let stop = AtomicBool::new(false);
    let seen = AtomicU64::new(0);
    let result = std::thread::scope(|scope| {
        scope.spawn(|| {
            while !stop.load(Ordering::Relaxed) {
                seen.store(word(at).load(Ordering::Acquire), Ordering::Release);
            }
        });
        let result = (1..=200u64).try_for_each(|value| {
            let child = call(SYS_FORK, 0, 0, 0);
            if child == 0 {
                // Keeps the page shared until it is written.
                std::thread::sleep(Duration::from_millis(5));
                call(SYS_EXIT_GROUP, 0, 0, 0);
            }
            word(at).store(value, Ordering::Release);
            let ok = spin(|| seen.load(Ordering::Acquire) == value);
            call(SYS_WAIT4, child as u64, 0, 0);
            if ok { Ok(()) } else { Err(format!("copy {value} is never seen by the other thread")) }
        });
        stop.store(true, Ordering::Relaxed);
        result
    });
    call(SYS_MUNMAP, at, PAGE, 0);
    result
}

static FAULTS: AtomicU64 = AtomicU64::new(0);
static REPAIRED: AtomicU64 = AtomicU64::new(0);

/// The page has gone: waits until the main thread has put one back.
extern "C" fn page_is_gone(_signal: i32) {
    let mine = FAULTS.fetch_add(1, Ordering::AcqRel) + 1;
    while REPAIRED.load(Ordering::Acquire) < mine {
        std::hint::spin_loop();
    }
}

/// One thread uses a page without end while another one takes it away.
fn pages_taken_away() -> Result<(), String> {
    const SECRET: u64 = 0x5EC2_E75E_C2E7_5EC2;
    let action = KernelSigAction {
        sa_handler: page_is_gone as *const () as usize as u64,
        sa_flags: SA_RESTORER,
        sa_restorer: sigreturn_trampoline as *const () as usize as u64,
        sa_mask: 0,
    };
    let mut former = KernelSigAction { sa_handler: 0, sa_flags: 0, sa_restorer: 0, sa_mask: 0 };
    // SAFETY: both structures are complete, and live during the call.
    unsafe { syscall4(SYS_RT_SIGACTION, SIGSEGV, &action as *const _ as u64, &mut former as *mut _ as u64, 8) };
    let at = map(0, MAP_PRIVATE | MAP_ANONYMOUS)?;
    // Far from `at`: a page that comes back at the same address belongs to the other thread again.
    let elsewhere = [(); 4].map(|()| map(0, MAP_PRIVATE | MAP_ANONYMOUS).unwrap_or(0));
    if elsewhere.contains(&0) {
        return Err("no memory".to_string());
    }
    let (stop, leaked) = (AtomicBool::new(false), AtomicU64::new(0));
    let result = std::thread::scope(|scope| {
        scope.spawn(|| {
            while !stop.load(Ordering::Relaxed) {
                // Reads and writes: both must fault once the page has gone.
                if word(at).fetch_add(1, Ordering::AcqRel) & !0xFFFF_FFFF == SECRET & !0xFFFF_FFFF {
                    leaked.fetch_add(1, Ordering::Relaxed);
                }
            }
        });
        let result = (0..300u64).try_for_each(|round| {
            let before = word(at).load(Ordering::Acquire);
            if !spin(|| word(at).load(Ordering::Acquire) != before) {
                return Err("the other thread does not run".to_string());
            }
            let faults = FAULTS.load(Ordering::Acquire);
            if round % 2 == 0 {
                call(SYS_MPROTECT, at, PAGE, PROT_READ);
                // Not one more write once the kernel has answered.
                let first = word(at).load(Ordering::Acquire);
                for _ in 0..2_000 {
                    if word(at).load(Ordering::Acquire) != first {
                        return Err(format!("round {round}: written after mprotect"));
                    }
                }
                spin(|| FAULTS.load(Ordering::Acquire) > faults);
                call(SYS_MPROTECT, at, PAGE, PROT_READ | PROT_WRITE);
            } else {
                call(SYS_MUNMAP, at, PAGE, 0);
                // The frame is free: these new pages are likely to get it.
                let others = elsewhere.map(|other| map(other, MAP_FIXED_NEW));
                for other in others.iter().flatten() {
                    word(*other).store(SECRET, Ordering::Release);
                }
                spin(|| FAULTS.load(Ordering::Acquire) > faults);
                let kept = others.iter().flatten().all(|other| word(*other).load(Ordering::Acquire) == SECRET);
                if !kept {
                    return Err(format!("round {round}: a thread writes into a page that has been given to another use"));
                }
                map(at, MAP_FIXED_NEW)?;
            }
            REPAIRED.store(FAULTS.load(Ordering::Acquire), Ordering::Release);
            Ok(())
        });
        stop.store(true, Ordering::Relaxed);
        // Whatever has happened, the other thread needs a page to end.
        let page = map(at, MAP_FIXED_NEW);
        REPAIRED.store(u64::MAX, Ordering::Release);
        result.and(page.map(drop))
    });
    for page in elsewhere.into_iter().chain([at]) {
        call(SYS_MUNMAP, page, PAGE, 0);
    }
    // SAFETY: what was there before.
    unsafe { syscall4(SYS_RT_SIGACTION, SIGSEGV, &former as *const _ as u64, 0, 8) };
    result?;
    match leaked.into_inner() {
        0 => Ok(()),
        times => Err(format!("a freed page was read {times} times")),
    }
}

/// Ends of a program whose other threads never enter the kernel.
fn ends() -> Result<(), String> {
    for round in 0..20 {
        for (how, wanted) in [("exit", 21), ("exec", 0)] {
            let status = Command::new("/bin/exo-compliance-runner").args(["--sec-helper", "sec-threads", how]).status();
            match status {
                Ok(status) if status.code() == Some(wanted) => {}
                other => return Err(format!("round {round}, {how}: {other:?}")),
            }
        }
        let mut child = Command::new("/bin/exo-compliance-runner").args(["--sec-helper", "sec-threads", "wait"]).spawn().map_err(|e| e.to_string())?;
        std::thread::sleep(Duration::from_millis(30));
        child.kill().map_err(|e| e.to_string())?;
        let status = child.wait().map_err(|e| e.to_string())?;
        if status.code().is_some() {
            return Err(format!("round {round}, kill: {status:?}"));
        }
    }
    Ok(())
}

/// The program that [`ends`] starts.
pub fn helper(how: &str) -> ! {
    if how == "pages" {
        match pages_taken_away() {
            Ok(()) => std::process::exit(0),
            Err(why) => {
                exo_log_line(&format!("VAR-33: {why}"));
                std::process::exit(23)
            }
        }
    }
    let started = AtomicU64::new(0);
    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                started.fetch_add(1, Ordering::AcqRel);
                loop {
                    std::hint::spin_loop();
                }
            });
        }
        while started.load(Ordering::Acquire) < 4 {
            std::thread::yield_now();
        }
        match how {
            "exit" => std::process::exit(21),
            "exec" => {
                let path = c"/bin/true".as_ptr() as u64;
                let argv = [path, 0];
                call(SYS_EXECVE, path, argv.as_ptr() as u64, argv[1..].as_ptr() as u64);
                std::process::exit(22)
            }
            _ => loop {
                std::thread::sleep(Duration::from_secs(1));
            },
        }
    })
}

pub fn run() -> Result<(), String> {
    let count = std::thread::available_parallelism().map_or(1, usize::from);
    exo_log_line(&format!("VAR-33: {count} processors"));
    locks_and_channels().map_err(|why| format!("locks: {why}"))?;
    ends().map_err(|why| format!("ends: {why}"))?;
    if count > 1 {
        at_the_same_time().map_err(|why| format!("same time: {why}"))?;
        copies_are_seen().map_err(|why| format!("copies: {why}"))?;
        let status = Command::new("/bin/exo-compliance-runner").args(["--sec-helper", "sec-threads", "pages"]).status();
        if !matches!(&status, Ok(status) if status.success()) {
            return Err(format!("pages: {status:?}"));
        }
    }
    Ok(())
}
