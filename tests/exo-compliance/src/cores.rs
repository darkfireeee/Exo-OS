//! Programs that run at the same time on several processors, and try to disturb each other.

use crate::raw::*;
use exo_abi::errno::ENOENT;
use exo_abi::numbers::*;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

pub const SIGKILL: u64 = 9;
const SIGSEGV: i64 = 11;
const LIMIT: Duration = Duration::from_secs(60);

pub fn call(nr: u64, a: u64, b: u64, c: u64) -> i64 {
    // SAFETY: the kernel checks every pointer.
    unsafe { syscall4(nr, a, b, c, 0) }
}

pub fn processor() -> u32 {
    let mut cpu = u32::MAX;
    call(SYS_GETCPU, &mut cpu as *mut _ as u64, 0, 0);
    cpu
}

/// Memory shared with the children: each word is used by one test at a time.
pub struct Shared(*const AtomicU64);

impl Shared {
    pub fn new() -> Result<Self, String> {
        // SAFETY: a new mapping, that nothing else uses.
        let at = unsafe { syscall6(SYS_MMAP, 0, 4096, PROT_READ | PROT_WRITE, MAP_SHARED | MAP_ANONYMOUS, u64::MAX, 0) };
        if at < 0 { Err(format!("mmap: {at}")) } else { Ok(Self(at as *const AtomicU64)) }
    }

    pub fn word(&self, i: usize) -> &AtomicU64 {
        assert!(i < 512);
        // SAFETY: inside the page mapped by `new`, never unmapped.
        unsafe { &*self.0.add(i) }
    }
}

/// Runs `work` in a child, whose status is what `work` returns.
pub fn child(work: impl FnOnce() -> i32) -> Result<u64, String> {
    match call(SYS_FORK, 0, 0, 0) {
        0 => {
            let status = work();
            call(SYS_EXIT_GROUP, status as u64, 0, 0);
            unreachable!()
        }
        pid if pid > 0 => Ok(pid as u64),
        errno => Err(format!("fork: {errno}")),
    }
}

/// Status of a child as `wait4` gives it.
pub fn wait(pid: u64) -> i64 {
    let mut status = 0i32;
    let got = call(SYS_WAIT4, pid, &mut status as *mut _ as u64, 0);
    if got == pid as i64 { status as i64 } else { got.min(-1) }
}

/// Waits for the other side without a system call: only a program that runs at the same time ends this.
fn spin_until(word: &AtomicU64, value: u64) -> bool {
    let began = Instant::now();
    let mut turns = 0u32;
    while word.load(Ordering::Acquire) != value {
        std::hint::spin_loop();
        turns = turns.wrapping_add(1);
        if turns % 4096 == 0 && began.elapsed() > LIMIT {
            return false;
        }
    }
    true
}

/// Two programs answer each other 20,000 times. On one processor, each answer would wait for the
/// end of a turn: minutes in all. Gives the processor of the other one.
fn at_the_same_time(shared: &Shared) -> Result<u32, String> {
    const ROUNDS: u64 = 20_000;
    const TRIES: usize = 50;
    let answer = || {
        shared.word(1).store(processor() as u64 + 1, Ordering::Release);
        for round in 0..ROUNDS {
            if !spin_until(shared.word(0), 2 * round + 1) {
                return 1;
            }
            shared.word(0).store(2 * round + 2, Ordering::Release);
        }
        0
    };
    // On a busy machine, the processor of this program may be the least busy one: try again later.
    let mut other = None;
    for _ in 0..TRIES {
        shared.word(0).store(0, Ordering::Release);
        shared.word(1).store(0, Ordering::Release);
        let pid = child(answer)?;
        while shared.word(1).load(Ordering::Acquire) == 0 {
            std::thread::sleep(Duration::from_millis(5));
        }
        if shared.word(1).load(Ordering::Acquire) != processor() as u64 + 1 {
            other = Some(pid);
            break;
        }
        call(SYS_KILL, pid, SIGKILL, 0);
        wait(pid);
        // On a slow machine, what keeps the other processor busy lasts longer than all the tries in a row.
        std::thread::sleep(Duration::from_millis(100));
    }
    let other = other.ok_or(format!("{TRIES} children, all on the processor of their parent"))?;
    let its_processor = shared.word(1).load(Ordering::Acquire) as u32 - 1;
    let began = Instant::now();
    let mut ok = true;
    for round in 0..ROUNDS {
        shared.word(0).store(2 * round + 1, Ordering::Release);
        ok = ok && spin_until(shared.word(0), 2 * round + 2);
    }
    let status = wait(other);
    if !ok || status != 0 || began.elapsed() > Duration::from_secs(40) {
        return Err(format!("two programs: {:?}, status {status}", began.elapsed()));
    }
    Ok(its_processor)
}

/// Children that compute, call the kernel, die on their own or are killed, everywhere at once.
fn storm(shared: &Shared) -> Result<(), String> {
    const CALLS: usize = 8;
    shared.word(2).store(0, Ordering::Release);
    for round in 0..25u64 {
        let mut children = Vec::new();
        for i in 0..CALLS as u64 {
            children.push(child(|| {
                // Values that a mix of registers or of pages between two programs would change.
                let mine = (round << 32 | i).wrapping_mul(0x9E37_79B9_7F4A_7C15);
                let floats: [f64; 8] = core::array::from_fn(|k| (mine >> 24) as f64 + k as f64);
                let mut page = vec![mine; 2048];
                for turn in 0..60u64 {
                    page[(turn as usize * 37) % 2048] ^= turn;
                    page[(turn as usize * 37) % 2048] ^= turn;
                    if turn % 7 == 0 {
                        call(SYS_GETPPID, 0, 0, 0);
                    }
                    let sum: f64 = std::hint::black_box(floats).iter().sum();
                    if page.iter().any(|&word| word != mine) || sum != (mine >> 24) as f64 * 8.0 + 28.0 {
                        shared.word(2).fetch_add(1, Ordering::AcqRel);
                    }
                }
                while i % 2 == 0 {
                    std::hint::spin_loop(); // killed below, in the middle of this
                }
                i as i32
            })?);
        }
        for (i, &pid) in children.iter().enumerate() {
            if i % 2 == 0 {
                call(SYS_KILL, pid, SIGKILL, 0);
            }
            let wanted = if i % 2 == 0 { SIGKILL as i64 } else { (i as i64) << 8 };
            let got = wait(pid);
            if got != wanted {
                return Err(format!("round {round}, child {i}: status {got:#x} instead of {wanted:#x}"));
            }
        }
    }
    match shared.word(2).load(Ordering::Acquire) {
        0 => Ok(()),
        wrong => Err(format!("{wrong} wrong values in memory or registers")),
    }
}

/// A program changes a path while the kernel reads it for another one, which has no right on one of
/// the two files: it must never get its content, nor any third thing.
fn path_that_changes(shared: &Shared) -> Result<(), String> {
    const OPEN: &str = "/tmp/core-aaaa";
    const CLOSED: &str = "/tmp/core-bbbb";
    let make = |path: &str, text: &str, mode: u64| {
        std::fs::write(path, text).map_err(|error| format!("{path}: {error}"))?;
        let name = format!("{path}\0");
        match call(SYS_CHMOD, name.as_ptr() as u64, mode, 0) { 0 => Ok(()), errno => Err(format!("chmod: {errno}")) }
    };
    make(OPEN, "open", 0o644)?;
    make(CLOSED, "SECRET", 0o600)?;
    let path = shared.word(64) as *const AtomicU64 as *const u8 as *mut u8;
    let as_words = |name: &str| {
        let mut bytes = [0u8; 16];
        bytes[..name.len()].copy_from_slice(name.as_bytes());
        [u64::from_le_bytes(bytes[..8].try_into().unwrap()), u64::from_le_bytes(bytes[8..].try_into().unwrap())]
    };
    let names = [as_words(OPEN), as_words(CLOSED)];
    let set = |which: usize| (0..2).for_each(|i| shared.word(64 + i).store(names[which][i], Ordering::Relaxed));
    set(0);
    shared.word(3).store(0, Ordering::Release);
    let reader = child(|| {
        if call(SYS_SETGID, 1000, 0, 0) != 0 || call(SYS_SETUID, 1000, 0, 0) != 0 {
            return 9;
        }
        let mut opened = 0;
        for _ in 0..4_000 {
            let fd = call(SYS_OPEN, path as u64, O_RDONLY, 0);
            if fd >= 0 {
                let mut text = [0u8; 8];
                let size = call(SYS_READ, fd as u64, text.as_mut_ptr() as u64, 8);
                call(SYS_CLOSE, fd as u64, 0, 0);
                if &text[..size.max(0) as usize] != b"open" {
                    return 2;
                }
                opened += 1;
            } else if fd != EACCES && fd != ENOENT && fd != EPERM {
                return 3;
            }
        }
        shared.word(3).store(1, Ordering::Release);
        if opened == 0 { 4 } else { 0 }
    })?;
    let began = Instant::now();
    let mut turn = 0;
    while shared.word(3).load(Ordering::Acquire) == 0 && began.elapsed() < LIMIT {
        set(turn % 2);
        turn += 1;
        if turn % 1024 == 0 && call(SYS_KILL, reader, 0, 0) != 0 {
            break;
        }
    }
    let status = wait(reader);
    let _ = std::fs::remove_file(OPEN);
    let _ = std::fs::remove_file(CLOSED);
    if status == 0 { Ok(()) } else { Err(format!("reader of a changing path: status {status:#x} after {turn} changes")) }
}

static CAUGHT: AtomicUsize = AtomicUsize::new(0);

extern "C" fn caught(_signal: i32) {
    CAUGHT.fetch_add(1, Ordering::SeqCst);
}

/// A signal reaches a program that never enters the kernel on its own.
fn signal_to_a_loop(shared: &Shared) -> Result<(), String> {
    shared.word(4).store(0, Ordering::Release);
    let pid = child(|| {
        let action = KernelSigAction {
            sa_handler: caught as *const () as usize as u64,
            sa_flags: SA_RESTORER,
            sa_restorer: sigreturn_trampoline as *const () as usize as u64,
            sa_mask: 0,
        };
        // SAFETY: `action` is complete, and lives during the call.
        unsafe { syscall4(SYS_RT_SIGACTION, SIGUSR1, &action as *const _ as u64, 0, 8) };
        shared.word(4).store(1, Ordering::Release);
        while CAUGHT.load(Ordering::Relaxed) < 100 {
            shared.word(5).store(CAUGHT.load(Ordering::Relaxed) as u64, Ordering::Release);
            std::hint::spin_loop();
        }
        0
    })?;
    if !spin_until(shared.word(4), 1) {
        return Err("the child does not start".into());
    }
    let began = Instant::now();
    for sent in 0..100 {
        while shared.word(5).load(Ordering::Acquire) < sent && began.elapsed() < LIMIT {
            std::hint::spin_loop();
        }
        call(SYS_KILL, pid, SIGUSR1, 0);
    }
    let status = wait(pid);
    if status != 0 || began.elapsed() > Duration::from_secs(5) {
        return Err(format!("100 signals: status {status:#x} after {:?}", began.elapsed()));
    }
    Ok(())
}

/// 5,000 answers through pipes: each side sleeps in the kernel, and is woken by the other processor.
fn pipes() -> Result<(), String> {
    let pipe = || {
        let mut ends = [0i32; 2];
        match call(SYS_PIPE, ends.as_mut_ptr() as u64, 0, 0) { 0 => Ok(ends.map(|end| end as u64)), errno => Err(format!("pipe: {errno}")) }
    };
    let (there, back) = (pipe()?, pipe()?);
    let one = |nr: u64, fd: u64, byte: &mut u8| call(nr, fd, byte as *mut _ as u64, 1) == 1;
    let pid = child(|| {
        let mut byte = 0;
        for _ in 0..5_000 {
            if !one(SYS_READ, there[0], &mut byte) || !one(SYS_WRITE, back[1], &mut byte) {
                return 1;
            }
        }
        0
    })?;
    let ok = (0..5_000u32).all(|i| {
        let (mut sent, mut got) = (i as u8, 0);
        one(SYS_WRITE, there[1], &mut sent) && one(SYS_READ, back[0], &mut got) && got == i as u8
    });
    let status = wait(pid);
    there.iter().chain(&back).for_each(|&end| { call(SYS_CLOSE, end, 0, 0); });
    if ok && status == 0 { Ok(()) } else { Err(format!("pipes: {ok}, status {status:#x}")) }
}

/// The tables of the kernel are at addresses that a program must not learn.
fn hidden_tables() -> Result<(), String> {
    let pid = child(|| {
        let mut table = [0u8; 10];
        // SAFETY: writes the 10 bytes of `table`, or is refused by the processor.
        unsafe { core::arch::asm!("sidt [{}]", in(reg) table.as_mut_ptr(), options(nostack)) };
        std::hint::black_box(table);
        0
    })?;
    // SAFETY: `cpuid` exists on every x86_64 processor.
    let has_umip = unsafe { core::arch::x86_64::__cpuid_count(7, 0) }.ecx & 1 << 2 != 0;
    let status = wait(pid);
    if has_umip && status & 0x7F != SIGSEGV {
        return Err(format!("a program reads where the table of interrupts is: status {status:#x}"));
    }
    Ok(())
}

static FAULTS: AtomicUsize = AtomicUsize::new(0);

extern "C" fn fault_again(_signal: i32) {
    // Returns to the same instruction, that is still forbidden.
    if FAULTS.fetch_add(1, Ordering::Relaxed) == 60_000 {
        call(SYS_EXIT_GROUP, 7, 0, 0);
    }
}

/// Interrupts that come at the very start of an exception, while the GS base is still the one that
/// the program has chosen. It points here to what looks like the data of the kernel.
pub fn faults_under_interrupts() -> Result<(), String> {
    const ARCH_SET_GS: u64 = 0x1001;
    const SIGILL: u64 = 4;
    let mut children = Vec::new();
    for _ in 0..4 {
        children.push(child(|| {
            let trap = vec![0x4141_4141_4141u64; 1024];
            let action = KernelSigAction {
                sa_handler: fault_again as *const () as usize as u64,
                sa_flags: SA_RESTORER,
                sa_restorer: sigreturn_trampoline as *const () as usize as u64,
                sa_mask: 0,
            };
            // SAFETY: `action` is complete, and lives during the call.
            unsafe { syscall4(SYS_RT_SIGACTION, SIGILL, &action as *const _ as u64, 0, 8) };
            if call(SYS_ARCH_PRCTL, ARCH_SET_GS, trap.as_ptr() as u64, 0) != 0 {
                return 1;
            }
            // SAFETY: the handler never lets this go on.
            unsafe { core::arch::asm!("ud2") };
            2
        })?);
    }
    // Read before the check, so that every child is collected.
    let statuses: Vec<i64> = children.into_iter().map(wait).collect();
    if statuses.iter().all(|&status| status == 7 << 8) { Ok(()) } else { Err(format!("statuses {statuses:x?}")) }
}

/// A program closes all its memory to itself, with the protection keys of the processor.
fn closed_to_itself() -> Result<(), String> {
    // SAFETY: `cpuid` exists on every x86_64 processor.
    let can = unsafe { core::arch::x86_64::__cpuid_count(7, 0) }.ecx & 1 << 4 != 0;
    if !can {
        return Ok(());
    }
    let pid = child(|| {
        // SAFETY: only this process loses its memory, and this is what is tested.
        unsafe { core::arch::asm!("wrpkru", in("eax") u32::MAX, in("ecx") 0, in("edx") 0) };
        std::hint::black_box(&FAULTS).load(Ordering::SeqCst) as i32
    })?;
    std::thread::sleep(Duration::from_secs(2));
    let mut status = 0i32;
    const WNOHANG: u64 = 1;
    let got = call(SYS_WAIT4, pid, &mut status as *mut _ as u64, WNOHANG);
    if got != pid as i64 {
        call(SYS_KILL, pid, SIGKILL, 0);
        wait(pid);
        return Err("a program without memory faults for ever".into());
    }
    if status as i64 & 0x7F == SIGSEGV { Ok(()) } else { Err(format!("a program without memory: status {status:#x}")) }
}

/// A program that has run for long starts others, while younger ones keep every processor busy: the
/// new ones must not wait until the young ones have run as long as their parent.
fn a_turn_for_the_new_ones(shared: &Shared) -> Result<(), String> {
    // Several on each processor: with a single one, the two take turns whatever their age.
    const HOGS: usize = 20;
    const NEW: usize = 8;
    let (go, stop) = (shared.word(98), shared.word(99));
    go.store(0, Ordering::Release);
    stop.store(0, Ordering::Release);
    // Sleeps while this one gets old, then starts the others.
    let young = child(|| {
        while go.load(Ordering::Acquire) == 0 {
            std::thread::sleep(Duration::from_millis(10));
        }
        let hogs: Vec<_> = (0..HOGS)
            .map(|_| {
                child(|| {
                    while stop.load(Ordering::Acquire) == 0 {
                        std::hint::spin_loop();
                    }
                    0
                })
            })
            .collect();
        hogs.into_iter().flatten().filter(|&pid| wait(pid) == 0).count() as i32
    })?;
    let burn = |time: Duration| {
        let began = Instant::now();
        while began.elapsed() < time {
            std::hint::spin_loop();
        }
    };
    burn(Duration::from_secs(6));
    go.store(1, Ordering::Release);
    burn(Duration::from_millis(500));
    let slowest = (0..NEW).try_fold(Duration::ZERO, |slowest, _| {
        let began = Instant::now();
        wait(child(|| 0)?);
        Ok::<_, String>(slowest.max(began.elapsed()))
    });
    stop.store(1, Ordering::Release);
    let hogs = wait(young) >> 8;
    match slowest? {
        _ if hogs != HOGS as i64 => Err(format!("{hogs} programs instead of {HOGS}")),
        time if time < Duration::from_millis(1500) => Ok(()),
        time => Err(format!("a new program waits {time:?} for its first turn")),
    }
}

/// Says where the test is: the last line tells which part never ends.
fn step(name: &str) {
    exo_log_line(&format!("VAR-30: {name}"));
}

pub fn run() -> Result<(), String> {
    hidden_tables()?;
    closed_to_itself()?;
    step("pipes");
    pipes()?;
    let shared = Shared::new()?;
    let mut processors = [u32::MAX; 4];
    for cpu in &mut processors {
        let pid = child(|| processor() as i32)?;
        *cpu = (wait(pid) >> 8) as u32;
    }
    step("a turn for the new ones");
    a_turn_for_the_new_ones(&shared)?;
    step("storm");
    storm(&shared)?;
    step("signals");
    signal_to_a_loop(&shared)?;
    let mut seen = processors.to_vec();
    // Not possible with a single processor.
    if std::thread::available_parallelism().is_ok_and(|count| count.get() > 1) {
        step("two programs");
        seen.push(at_the_same_time(&shared)?);
        step("path that changes");
        path_that_changes(&shared)?;
    }
    // The children leave the processor of their parent to it, unless the others have more to do.
    seen.push(processor());
    seen.sort_unstable();
    seen.dedup();
    exo_log_line(&format!("VAR-30: programs seen on processors {seen:?}"));
    Ok(())
}
