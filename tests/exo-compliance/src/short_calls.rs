//! Calls that several processors make at the same time without the lock of the kernel, and what could go wrong there:
//! wrong addresses, memory that goes away during the call, copies of a program, signals, refusals.

use crate::cores::{call, child, wait, Shared, SIGKILL};
use crate::raw::*;
use crate::security_and_phoenix::in_quarantine;
use exo_abi::errno::{EFAULT, EINVAL, ENOSYS, EPERM};
use exo_abi::numbers::*;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

type Answer = Result<(), String>;

const PAGE: u64 = 4096;
const PATTERN: u64 = 0x5AFE_5AFE_5AFE_5AFE;
const MONOTONIC: u64 = 1;

/// `count` new pages, at `at` if it is not 0.
fn pages(at: u64, count: u64, rights: u64) -> Result<u64, String> {
    let fixed = if at == 0 { 0 } else { MAP_FIXED };
    // SAFETY: `at` is only given for pages reserved by the same test.
    let got = unsafe { syscall6(SYS_MMAP, at, count * PAGE, rights, MAP_PRIVATE | MAP_ANONYMOUS | fixed, u64::MAX, 0) };
    if got > 0 { Ok(got as u64) } else { Err(format!("mmap: {got}")) }
}

fn word(at: u64) -> &'static AtomicU64 {
    // SAFETY: the callers only give words of pages that they have mapped, and that stay readable meanwhile.
    unsafe { &*(at as *const AtomicU64) }
}

fn clock(to: u64) -> i64 {
    call(SYS_CLOCK_GETTIME, MONOTONIC, to, 0)
}

/// A wrong address is refused as before, and nothing around it changes.
fn wrong_addresses() -> Answer {
    let place = pages(0, 4, PROT_READ | PROT_WRITE)?;
    // Not there yet: the first store of all.
    if clock(place + 8) != 0 || word(place + 8).load(Ordering::Relaxed) | word(place + 16).load(Ordering::Relaxed) == 0 {
        return Err("a page that is not there yet".into());
    }
    let (read_only, nothing) = (place + PAGE, place + 2 * PAGE);
    word(read_only).store(PATTERN, Ordering::Relaxed);
    word(nothing - 8).store(PATTERN, Ordering::Relaxed);
    for (at, rights) in [(read_only, PROT_READ), (nothing, PROT_NONE)] {
        if call(SYS_MPROTECT, at, PAGE, rights) != 0 {
            return Err("mprotect".into());
        }
    }
    let kernel = [1 << 47, (1 << 47) - 8, 0xFFFF_8000_0000_0000, 0xFFFF_FFFF_8010_0000, u64::MAX - 3, 0x8000_0000_0000_0000];
    for at in kernel.into_iter().chain([read_only, read_only - 8, nothing, nothing + PAGE - 8, 8]) {
        for (name, got) in [("clock", clock(at)), ("processor", call(SYS_GETCPU, at.max(16), 0, 0)), ("node", call(SYS_GETCPU, 0, at.max(16), 0))] {
            // Four bytes just before the forbidden page are allowed.
            let is_allowed = name != "clock" && at == read_only - 8;
            if got != if is_allowed { 0 } else { EFAULT } {
                return Err(format!("{name} at {at:#x}: {got}"));
            }
        }
    }
    let others = [clock(0), call(SYS_CLOCK_GETTIME, 9999, place, 0), call(SYS_GETCPU, 0, 0, 0)];
    let kept = [read_only, nothing - 8].map(|at| word(at).load(Ordering::Relaxed));
    call(SYS_MUNMAP, place, 4 * PAGE, 0);
    if others != [EFAULT, EINVAL, 0] || kept != [PATTERN; 2] {
        return Err(format!("{others:?}, {kept:#x?}"));
    }
    Ok(())
}

/// Two threads have the clock stored in a page that a third one takes away, closes or gives back without end. What the
/// page held goes to other pages at once: nothing may be stored there any more.
fn memory_that_goes_away() -> Answer {
    const OTHERS: u64 = 4;
    let place = pages(0, 2 + OTHERS, PROT_NONE)?;
    let others = place + PAGE;
    let is_over = AtomicBool::new(false);
    let (stored, refused, wrong) = (AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0));
    let result = std::thread::scope(|scope| {
        for i in 0..2u64 {
            let (is_over, stored, refused, wrong) = (&is_over, &stored, &refused, &wrong);
            scope.spawn(move || {
                let mut turn = 0u64;
                while !is_over.load(Ordering::Relaxed) {
                    turn += 1;
                    let at = place + (turn * 176 + i * 16) % PAGE;
                    let got = if turn % 3 == 0 { call(SYS_GETCPU, at, at + 4, 0) } else { clock(at) };
                    match got {
                        0 => stored.fetch_add(1, Ordering::Relaxed),
                        EFAULT => refused.fetch_add(1, Ordering::Relaxed),
                        _ => wrong.fetch_add(1, Ordering::Relaxed),
                    };
                }
            });
        }
        let change = || -> Answer {
            let began = Instant::now();
            let mut round = 0u64;
            while began.elapsed() < Duration::from_millis(1200) {
                round += 1;
                pages(place, 1, PROT_READ | PROT_WRITE)?;
                word(place + 8 * (round % 512)).store(1, Ordering::Relaxed);
                let end = Instant::now() + Duration::from_micros(round % 5 * 20);
                while Instant::now() < end {}
                if round % 2 == 0 {
                    // Closed: what is there stays.
                    if call(SYS_MPROTECT, place, PAGE, PROT_READ) != 0 {
                        return Err("mprotect".into());
                    }
                    let look = || (0..512).fold(0u64, |sum, i| sum.rotate_left(7) ^ word(place + 8 * i).load(Ordering::Relaxed));
                    let before = look();
                    if (0..20).any(|_| look() != before) {
                        return Err(format!("round {round}: a closed page changes"));
                    }
                }
                if round % 3 == 0 {
                    call(SYS_MUNMAP, place, PAGE, 0);
                } else {
                    pages(place, 1, PROT_NONE)?;
                }
                pages(others, OTHERS, PROT_READ | PROT_WRITE)?;
                let words = || (0..OTHERS * PAGE / 8).map(|i| word(others + 8 * i));
                words().for_each(|word| word.store(PATTERN, Ordering::Relaxed));
                for _ in 0..3 {
                    if let Some(found) = words().map(|word| word.load(Ordering::Relaxed)).find(|&found| found != PATTERN) {
                        return Err(format!("round {round}: {found:#x} in the page of somebody else"));
                    }
                }
                pages(others, OTHERS, PROT_NONE)?;
            }
            println!("VAR-43: {round} changes");
            Ok(())
        };
        let result = change();
        is_over.store(true, Ordering::Relaxed);
        result
    });
    call(SYS_MUNMAP, place, (2 + OTHERS) * PAGE, 0);
    result?;
    let [stored, refused, wrong] = [stored, refused, wrong].map(AtomicU64::into_inner);
    if stored == 0 || refused == 0 || wrong != 0 {
        return Err(format!("{stored} stored, {refused} refused, {wrong} wrong answers"));
    }
    Ok(())
}

/// A program is copied while its threads have the clock stored in its memory: the copy keeps what it got.
fn copied_meanwhile() -> Answer {
    let place = pages(0, 1, PROT_READ | PROT_WRITE)?;
    let is_over = AtomicBool::new(false);
    let result = std::thread::scope(|scope| {
        for i in 0..2u64 {
            let is_over = &is_over;
            scope.spawn(move || {
                let mut turn = i;
                while !is_over.load(Ordering::Relaxed) {
                    turn += 2;
                    clock(place + turn * 16 % PAGE);
                }
            });
        }
        let copy = || -> Answer {
            for round in 0..60 {
                let pid = child(|| {
                    let look = || (0..512).fold(0u64, |sum, i| sum.rotate_left(7) ^ word(place + 8 * i).load(Ordering::Relaxed));
                    let before = look();
                    i32::from((0..100).any(|_| look() != before))
                })?;
                let status = wait(pid);
                if status != 0 {
                    return Err(format!("copy {round}: its memory changes: {status:#x}"));
                }
            }
            Ok(())
        };
        let result = copy();
        is_over.store(true, Ordering::Relaxed);
        result
    });
    call(SYS_MUNMAP, place, PAGE, 0);
    result
}

static CAUGHT: AtomicU64 = AtomicU64::new(0);

extern "C" fn caught(_signal: i32) {
    CAUGHT.fetch_add(1, Ordering::SeqCst);
}

/// A program that only makes such calls still gets its signals, and can be stopped.
fn signals() -> Answer {
    const SIGUSR1: u64 = 10;
    const COUNT: u64 = 200;
    let shared = Shared::new()?;
    let pid = child(|| {
        let action = KernelSigAction {
            sa_handler: caught as *const () as usize as u64,
            sa_flags: SA_RESTORER,
            sa_restorer: sigreturn_trampoline as *const () as usize as u64,
            sa_mask: 0,
        };
        // SAFETY: `action` is complete, and lives during the call.
        if unsafe { syscall4(SYS_RT_SIGACTION, SIGUSR1, &raw const action as u64, 0, 8) } != 0 {
            return 1;
        }
        let own = call(SYS_GETPID, 0, 0, 0);
        let mut time = [0u64; 2];
        loop {
            let before = time;
            let right = call(SYS_GETPID, 0, 0, 0) == own && clock(time.as_mut_ptr() as u64) == 0 && time >= before;
            shared.word(1).fetch_add(u64::from(!right), Ordering::Relaxed);
            shared.word(0).store(CAUGHT.load(Ordering::Relaxed) + 1, Ordering::Release);
        }
    })?;
    // How long until the program has seen `count` signals.
    let seen = |count: u64| {
        let began = Instant::now();
        while shared.word(0).load(Ordering::Acquire) != count + 1 {
            if began.elapsed() > Duration::from_secs(5) {
                return Err(format!("signal {count} is lost"));
            }
            std::hint::spin_loop();
        }
        Ok(began.elapsed())
    };
    let result = seen(0).and_then(|_| {
        (1..=COUNT).try_fold(Duration::ZERO, |longest, count| {
            call(SYS_KILL, pid, SIGUSR1, 0);
            Ok(longest.max(seen(count)?))
        })
    });
    let began = Instant::now();
    call(SYS_KILL, pid, SIGKILL, 0);
    let status = wait(pid);
    println!("VAR-43: a signal after {:?} at most, the end after {:?}", result?, began.elapsed());
    match (status, shared.word(1).load(Ordering::Relaxed)) {
        (9, 0) => Ok(()),
        (status, wrong) => Err(format!("status {status:#x}, {wrong} wrong answers")),
    }
}

/// Each processor gets its own answers: what is refused to one program is not to the others, and the other way round.
fn refused_and_allowed() -> Answer {
    /// Everything but the network and new programs.
    const WITHOUT_FORK: u64 = 0x1_E45F;
    const TURNS: u32 = 3000;
    const CONFINED: i32 = 42;
    let shared = Shared::new()?;
    let ready = |own: usize| {
        shared.word(own).store(1, Ordering::Release);
        while (0..4).any(|i| shared.word(i).load(Ordering::Acquire) == 0) {
            std::hint::spin_loop();
        }
    };
    let mut pids = Vec::new();
    pids.push(child(|| {
        let is_done = call(SYS_EXO_PLEDGE, WITHOUT_FORK, 0, 0) == 0;
        ready(0);
        if !is_done {
            return 2;
        }
        for turn in 0..TURNS {
            match call(SYS_FORK, 0, 0, 0) {
                EPERM => {}
                0 => return 0,
                _ => return 3,
            }
            if turn % 8 == 0 && call(SYS_GETPPID, 0, 0, 0) <= 0 {
                // It insists on what it has given up: `exo_shield` confines it, and then everything is refused.
                return if in_quarantine() { CONFINED } else { 4 };
            }
        }
        0
    })?);
    pids.push(child(|| {
        ready(1);
        let is_unknown = |nr| call(nr, 0, 0, 0) == ENOSYS;
        i32::from(!(0..TURNS).all(|_| is_unknown(100_000) && is_unknown(u64::MAX))) * 5
    })?);
    for i in 2..4 {
        pids.push(child(|| {
            ready(i);
            let own = call(SYS_GETPID, 0, 0, 0);
            let mut time = [0u64; 2];
            for _ in 0..TURNS {
                let before = time;
                if clock(time.as_mut_ptr() as u64) != 0 || time < before || call(SYS_GETPID, 0, 0, 0) != own {
                    return 6;
                }
            }
            0
        })?);
    }
    let statuses: Vec<i64> = pids.into_iter().map(wait).collect();
    // Nothing is taken from the others because of it.
    let (insists, others) = (statuses[0], &statuses[1..]);
    println!("VAR-43: the one that insists: {insists:#x}");
    if [0, i64::from(CONFINED) << 8].contains(&insists) && others == [0; 3] { Ok(()) } else { Err(format!("{statuses:x?}")) }
}

pub fn run() -> Result<(), String> {
    let tests: [(&str, fn() -> Answer); 5] = [
        ("wrong addresses", wrong_addresses),
        ("memory that goes away", memory_that_goes_away),
        ("copied meanwhile", copied_meanwhile),
        ("signals", signals),
        ("refused and allowed", refused_and_allowed),
    ];
    for (name, test) in tests {
        let began = Instant::now();
        test().map_err(|error| format!("{name}: {error}"))?;
        println!("VAR-43: {name} ({:?})", began.elapsed());
    }
    Ok(())
}
