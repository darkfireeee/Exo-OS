//! Programs that run at the same time on several processors, and try to disturb each other.

use crate::raw::*;
use exo_abi::errno::ENOENT;
use exo_abi::numbers::*;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

const SIGKILL: u64 = 9;
const SIGSEGV: i64 = 11;
const LIMIT: Duration = Duration::from_secs(60);

fn call(nr: u64, a: u64, b: u64, c: u64) -> i64 {
    // SAFETY: the kernel checks every pointer.
    unsafe { syscall4(nr, a, b, c, 0) }
}

fn processor() -> u32 {
    let mut cpu = u32::MAX;
    call(SYS_GETCPU, &mut cpu as *mut _ as u64, 0, 0);
    cpu
}

/// Memory shared with the children: each word is used by one test at a time.
struct Shared(*const AtomicU64);

impl Shared {
    fn new() -> Result<Self, String> {
        // SAFETY: a new mapping, that nothing else uses.
        let at = unsafe { syscall6(SYS_MMAP, 0, 4096, PROT_READ | PROT_WRITE, MAP_SHARED | MAP_ANONYMOUS, u64::MAX, 0) };
        if at < 0 { Err(format!("mmap: {at}")) } else { Ok(Self(at as *const AtomicU64)) }
    }

    fn word(&self, i: usize) -> &AtomicU64 {
        assert!(i < 512);
        // SAFETY: inside the page mapped by `new`, never unmapped.
        unsafe { &*self.0.add(i) }
    }
}

/// Runs `work` in a child, whose status is what `work` returns.
fn child(work: impl FnOnce() -> i32) -> Result<u64, String> {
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
fn wait(pid: u64) -> i64 {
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
/// end of a turn: minutes in all.
fn at_the_same_time(shared: &Shared) -> Result<(), String> {
    const ROUNDS: u64 = 20_000;
    let began = Instant::now();
    let other = child(|| {
        shared.word(1).store(processor() as u64 + 1, Ordering::Release);
        for round in 0..ROUNDS {
            if !spin_until(shared.word(0), 2 * round + 1) {
                return 1;
            }
            shared.word(0).store(2 * round + 2, Ordering::Release);
        }
        0
    })?;
    let mut ok = true;
    for round in 0..ROUNDS {
        shared.word(0).store(2 * round + 1, Ordering::Release);
        ok = ok && spin_until(shared.word(0), 2 * round + 2);
    }
    let (status, mine, theirs) = (wait(other), processor() as u64, shared.word(1).load(Ordering::Acquire) - 1);
    if !ok || status != 0 || mine == theirs || began.elapsed() > Duration::from_secs(20) {
        return Err(format!("two programs, processors {mine} and {theirs}, {:?}, status {status}", began.elapsed()));
    }
    Ok(())
}

/// The threads of a program stay on one processor.
fn threads_stay() -> Result<(), String> {
    let home = processor();
    let seen: Vec<u32> = std::thread::scope(|scope| {
        let threads: Vec<_> = (0..6)
            .map(|_| {
                scope.spawn(|| {
                    (0..50).map(|_| { std::thread::yield_now(); processor() }).find(|&cpu| cpu != home).unwrap_or(home)
                })
            })
            .collect();
        threads.into_iter().map(|thread| thread.join().unwrap_or(u32::MAX)).collect()
    });
    if seen.iter().any(|&cpu| cpu != home) {
        return Err(format!("threads on {seen:?}, program on {home}"));
    }
    let mut mask = 0u64;
    call(SYS_SCHED_GETAFFINITY, 0, 8, &mut mask as *mut _ as u64);
    if mask != 1 << home {
        return Err(format!("allowed processors {mask:#x}, program on {home}"));
    }
    let everywhere = u64::MAX;
    if call(SYS_SCHED_SETAFFINITY, 0, 8, &everywhere as *const _ as u64) != 0 {
        return Err("a mask with its own processor is refused".into());
    }
    Ok(())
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

pub fn run() -> Result<(), String> {
    hidden_tables()?;
    threads_stay()?;
    pipes()?;
    let shared = Shared::new()?;
    let mut processors = [u32::MAX; 4];
    for cpu in &mut processors {
        let pid = child(|| processor() as i32)?;
        *cpu = (wait(pid) >> 8) as u32;
    }
    storm(&shared)?;
    signal_to_a_loop(&shared)?;
    // Not possible with a single processor.
    if processors.contains(&1) {
        at_the_same_time(&shared)?;
        path_that_changes(&shared)?;
    }
    exo_log_line(&format!("VAR-30: programs seen on processors {processors:?}"));
    Ok(())
}
