//! VAR-51: the lives of processes. A priority nobody would ask for, hundreds that wait, signals at bad moments,
//! threads around an `execve`: nobody is lost, nobody lasts for ever, and the settings that the kernel accepts are kept.

use crate::cores::{call, child, wait, Shared, SIGKILL};
use crate::raw::*;
use exo_abi::numbers::*;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

type Answer = Result<(), String>;

const SELF_BIN: &str = "/bin/exo-compliance-runner";
const SCHED_NORMAL: u64 = 0;
const SCHED_IDLE: u64 = 5;
const SIGHUP: u64 = 1;
const SIGTRAP: u64 = 5;
const SIGALRM: u64 = 14;
const SIGCHLD: u64 = 17;
const SIGCONT: u64 = 18;
const SIGTSTP: u64 = 20;
const SIGURG: u64 = 23;
const SIGWINCH: u64 = 28;
const SIG_DFL: u64 = 0;
const SIG_IGN: u64 = 1;
const SA_NODEFER: u64 = 0x4000_0000;
const SA_RESTART: u64 = 0x1000_0000;
const NOHANG: u64 = 1;
const UNTRACED: u64 = 2;
const ECHILD: i64 = -10;
const PR_SET_PDEATHSIG: u64 = 1;

fn millis(n: u64) {
    std::thread::sleep(Duration::from_millis(n));
}

fn wait4(pid: u64, options: u64) -> (i64, i32) {
    let mut status = 0i32;
    (call(SYS_WAIT4, pid, &raw mut status as u64, options), status)
}

/// The end of a child, or its death if it takes too long.
fn end_of(pid: u64, seconds: u64) -> Result<i32, String> {
    let limit = Instant::now() + Duration::from_secs(seconds);
    loop {
        match wait4(pid, NOHANG) {
            (0, _) if Instant::now() < limit => millis(5),
            (0, _) => {
                call(SYS_KILL, pid, SIGKILL, 0);
                millis(300);
                let gone = wait4(pid, NOHANG).0 != 0;
                return Err(format!("still there after {seconds} s{}", if gone { "" } else { ", and nothing kills it" }));
            }
            (_, status) => return Ok(status),
        }
    }
}

fn ends_with(what: &str, code: i32, work: impl FnOnce() -> i32) -> Answer {
    let status = end_of(child(work)?, 20).map_err(|why| format!("{what}: {why}"))?;
    if status == code << 8 { Ok(()) } else { Err(format!("{what}: status {status:#x} instead of {:#x}", code << 8)) }
}

fn policy(of: u64, policy: u64) -> i64 {
    let priority = 0i32;
    call(SYS_SCHED_SETSCHEDULER, of, policy, &raw const priority as u64)
}

fn handle(signal: u64, handler: u64, flags: u64) -> i64 {
    let action = KernelSigAction { sa_handler: handler, sa_flags: SA_RESTORER | flags, sa_restorer: sigreturn_trampoline as *const () as usize as u64, sa_mask: 0 };
    // SAFETY: the kernel copies the action.
    unsafe { syscall4(SYS_RT_SIGACTION, signal, &raw const action as u64, 0, 8) }
}

/// The priority of those that run when nobody else does: they still run, sleep, wake up and have children.
fn the_last_ones_live_too() -> Answer {
    ends_with("a program of the last priority that sleeps", 7, || {
        if policy(0, SCHED_IDLE) != 0 {
            return 1;
        }
        millis(20);
        match child(|| 3) {
            Ok(pid) if wait(pid) == 3 << 8 => 7,
            _ => 2,
        }
    })?;
    // Somebody else gives it this priority while it sleeps.
    let pid = child(|| {
        for _ in 0..40 {
            millis(5);
        }
        8
    })?;
    millis(30);
    if policy(pid, SCHED_IDLE) != 0 {
        return Err("a parent may not change its child".into());
    }
    match end_of(pid, 20).map_err(|why| format!("a program moved to the last priority: {why}"))? {
        0x800 => {}
        status => return Err(format!("a program moved to the last priority: status {status:#x}")),
    }
    // One that never sleeps, on the same processor: it does not take the time of the others.
    let shared = Shared::new()?;
    let here = crate::cores::processor();
    let mask = 1u64 << here;
    let busy = |word: usize| {
        call(SYS_SCHED_SETAFFINITY, 0, 8, &raw const mask as u64);
        if word == 0 {
            policy(0, SCHED_IDLE);
        }
        loop {
            shared.word(word).fetch_add(1, Ordering::Relaxed);
        }
    };
    let last = child(|| busy(0))?;
    let normal = child(|| busy(1))?;
    millis(1500);
    let counts = (shared.word(0).load(Ordering::Relaxed), shared.word(1).load(Ordering::Relaxed));
    for pid in [last, normal] {
        call(SYS_KILL, pid, SIGKILL, 0);
        end_of(pid, 10).map_err(|why| format!("busy at the last priority: {why}"))?;
    }
    if counts.1 < counts.0.saturating_mul(4) {
        return Err(format!("the last priority takes the time of the others: {} against {}", counts.0, counts.1));
    }
    // It never wins what it had given away.
    ends_with("nice", 0, || {
        call(SYS_SETPRIORITY, 0, 0, 10);
        policy(0, SCHED_IDLE);
        policy(0, SCHED_NORMAL);
        i32::from(20 - call(SYS_GETPRIORITY, 0, 0, 0) < 10) * i32::from(call(SYS_GETUID, 0, 0, 0) != 0)
    })
}

/// Each one waits for its child, much deeper than any table of the kernel.
fn a_long_line_of_waiters() -> Answer {
    const DEPTH: u64 = 300;
    let shared = Shared::new()?;
    fn line(shared: &Shared, left: u64) -> i32 {
        shared.word(0).fetch_add(1, Ordering::AcqRel);
        if left == 0 {
            // The others wait by now.
            millis(1500);
            return 5;
        }
        match child(|| line(shared, left - 1)) {
            // Killed: which one of them, and by what.
            Ok(pid) => match wait(pid) {
                status @ 0.. if status & 0x7f != 0 => 100 + (status & 0x7f) as i32,
                status => (status >> 8) as i32,
            },
            Err(_) => 6,
        }
    }
    let status = end_of(child(|| line(&shared, DEPTH))?, 90).map_err(|why| format!("{DEPTH} that wait: {why}, {} started", shared.word(0).load(Ordering::Relaxed)))?;
    if status == 5 << 8 { Ok(()) } else { Err(format!("{DEPTH} that wait: status {status:#x}")) }
}

/// Killed while they wait, or called away a thousand times: no trace of them stays where they waited.
fn those_that_stop_waiting() -> Answer {
    for round in 0..30 {
        let waiter = child(|| {
            let _ = child(|| {
                millis(40);
                0
            })
            .map(wait);
            0
        })?;
        millis(5);
        call(SYS_KILL, waiter, SIGKILL, 0);
        end_of(waiter, 10).map_err(|why| format!("killed while it waits, round {round}: {why}"))?;
        // Each of these ends wakes those that wait.
        for _ in 0..4 {
            end_of(child(|| 0)?, 10)?;
        }
    }
    extern "C" fn nothing(_: i32) {}
    ends_with("called away a thousand times", 0, || {
        handle(SIGALRM, nothing as *const () as usize as u64, 0);
        let every_ms = [0u64, 1000, 0, 1000];
        let Ok(pid) = child(|| {
            millis(3000);
            4
        }) else { return 1 };
        call(SYS_SETITIMER, 0, every_ms.as_ptr() as u64, 0);
        let mut away = 0;
        loop {
            match wait4(pid, 0) {
                (-4, _) => away += 1,
                (_, status) => {
                    let never = [0u64; 4];
                    call(SYS_SETITIMER, 0, never.as_ptr() as u64, 0);
                    return if status != 4 << 8 { 2 } else if away < 100 { 3 } else { 0 };
                }
            }
        }
    })?;
    a_long_line_of_waiters().map_err(|why| format!("after a thousand calls away: {why}"))
}

/// `SIG_DFL` is what each signal does without a handler: most of them kill, some do nothing, some stop.
fn the_default_of_each_signal() -> Answer {
    ends_with("SIG_DFL for signals that do nothing", 0, || {
        for signal in [SIGCHLD, SIGWINCH, SIGURG, SIGCONT] {
            if handle(signal, SIG_DFL, 0) != 0 {
                return 1;
            }
            call(SYS_KILL, call(SYS_GETPID, 0, 0, 0) as u64, signal, 0);
        }
        match child(|| 9) {
            Ok(pid) if wait(pid) == 9 << 8 => 0,
            _ => 2,
        }
    })?;
    let pid = child(|| {
        handle(SIGTSTP, SIG_DFL, 0);
        call(SYS_KILL, call(SYS_GETPID, 0, 0, 0) as u64, SIGTSTP, 0);
        6
    })?;
    let limit = Instant::now() + Duration::from_secs(5);
    let (who, status) = loop {
        match wait4(pid, NOHANG | UNTRACED) {
            (0, _) if Instant::now() < limit => millis(5),
            found => break found,
        }
    };
    if who != pid as i64 || status & 0xff != 0x7f {
        return Err(format!("SIGTSTP with SIG_DFL: {who} {status:#x}, it should stop"));
    }
    call(SYS_KILL, pid, SIGCONT, 0);
    match end_of(pid, 10)? {
        0x600 => Ok(()),
        status => Err(format!("after SIGCONT: {status:#x}")),
    }
}

/// `waitid` tells what it is asked, and only looks when it is asked to look.
fn a_look_at_a_child() -> Answer {
    const P_PID: u64 = 1;
    const STOPPED: u64 = 2;
    const EXITED: u64 = 4;
    const CONTINUED: u64 = 8;
    const NOWAIT: u64 = 1 << 24;
    ends_with("waitid", 0, || {
        let Ok(pid) = child(|| {
            millis(300);
            11
        }) else { return 1 };
        let ask = |options: u64| {
            let mut told = [0i32; 32];
            // SAFETY: the kernel writes what it knows of the child.
            let got = unsafe { syscall5(SYS_WAITID, P_PID, pid, told.as_mut_ptr() as u64, options, 0) };
            // si_signo, si_code, si_pid, si_status.
            (got, [told[0], told[2], told[4], told[6]])
        };
        let nothing = (0, [0; 4]);
        if ask(EXITED | NOHANG) != nothing || ask(0).0 != EINVAL as i64 || ask(1 << 12 | EXITED).0 != EINVAL as i64 {
            return 2;
        }
        let ended = (0, [SIGCHLD as i32, 1, pid as i32, 11]);
        if ask(EXITED | NOWAIT) != ended {
            println!("VAR-51: waitid: {:?} instead of {ended:?}", ask(EXITED | NOWAIT));
            return 3;
        }
        // It is still there, for whoever asks for the end, and for nobody else.
        if ask(STOPPED | CONTINUED | NOHANG) != nothing || ask(EXITED) != ended {
            return 4;
        }
        i32::from(ask(EXITED).0 != ECHILD) * 5
    })
}

/// A parent that does not want to know has no dead children to bury.
fn children_nobody_wants_to_bury() -> Answer {
    ends_with("SIGCHLD ignored", 0, || {
        handle(SIGCHLD, SIG_IGN, 0);
        for _ in 0..50 {
            if child(|| 0).is_err() {
                return 1;
            }
        }
        let limit = Instant::now() + Duration::from_secs(5);
        // It waits for all of them, and then there is nobody.
        while wait4(u64::MAX, 0).0 != ECHILD {
            if Instant::now() > limit {
                return 2;
            }
        }
        0
    })
}

/// What a program runs after an `execve` with several threads: it has a thread, a child, and its own end.
pub fn after_exec(how: &str) -> ! {
    let status = match how {
        "threads" => {
            let thread = std::thread::Builder::new().spawn(|| 3).map(|thread| thread.join().unwrap_or(0));
            let bury = child(|| 4).map(wait);
            match (thread, bury) {
                (Ok(3), Ok(0x400)) => 7,
                found => {
                    println!("VAR-51: after execve: {found:?}");
                    8
                }
            }
        }
        // The signal that came before is still there.
        _ => {
            let mut set = 0u64;
            call(SYS_RT_SIGPENDING, &raw mut set as u64, 8, 0);
            if set & (1 << (SIGUSR1 - 1)) != 0 { 7 } else { 9 }
        }
    };
    std::process::exit(status)
}

fn execute(how: &str) -> i32 {
    let words: Vec<_> = [SELF_BIN, "--sec-helper", "var51", how].iter().map(|word| std::ffi::CString::new(*word).unwrap_or_default()).collect();
    let mut arguments: Vec<_> = words.iter().map(|word| word.as_ptr() as u64).collect();
    arguments.push(0);
    let nothing = [0u64];
    call(SYS_EXECVE, words[0].as_ptr() as u64, arguments.as_ptr() as u64, nothing.as_ptr() as u64);
    1
}

fn execve_among_threads() -> Answer {
    for _ in 0..5 {
        ends_with("execve with three threads", 7, || {
            for i in 0..3u64 {
                std::thread::spawn(move || loop {
                    if i == 0 { std::hint::spin_loop() } else { millis(i) }
                });
            }
            millis(20);
            execute("threads")
        })?;
    }
    ends_with("a signal that waits during an execve", 7, || {
        let set = 1u64 << (SIGUSR1 - 1);
        // SAFETY: the kernel copies the set.
        unsafe { syscall4(SYS_RT_SIGPROCMASK, SIG_BLOCK, &raw const set as u64, 0, 8) };
        call(SYS_KILL, call(SYS_GETPID, 0, 0, 0) as u64, SIGUSR1, 0);
        execute("signal")
    })
}

fn free_kib() -> u64 {
    // struct sysinfo: uptime, 3 loads, totalram, freeram…
    let mut info = [0u64; 16];
    call(SYS_SYSINFO, info.as_mut_ptr() as u64, 0, 0);
    info[5] >> 10
}

/// Threads that the kernel refuses cost nothing.
fn refused_threads_cost_nothing() -> Answer {
    ends_with("refused threads", 0, || {
        while std::thread::Builder::new().stack_size(16 << 10).spawn(|| loop { millis(60_000) }).is_ok() {}
        const THREAD: u64 = 0x0001_0000 | 0x100 | 0x200 | 0x400 | 0x800;
        let mut stack = [0u64; 64];
        let top = stack.as_mut_ptr() as u64 + 256;
        let refuse = |times: u32| {
            for _ in 0..times {
                // SAFETY: the kernel refuses it; if not, the thread ends at once on its own stack.
                if unsafe { syscall5(SYS_CLONE, THREAD, top, 0, 0, 0) } == 0 {
                    call(SYS_EXIT, 0, 0, 0);
                }
            }
        };
        refuse(500);
        let before = free_kib();
        refuse(20_000);
        let lost = before.saturating_sub(free_kib());
        if lost > 8 << 10 {
            println!("VAR-51: 20000 refused threads cost {lost} KiB");
            1
        } else {
            0
        }
    })
}

/// A program that answers each call with another one, and never comes to the order to end.
fn nothing_goes_before_an_order_to_end() -> Answer {
    extern "C" fn again(signal: i32) {
        call(SYS_KILL, call(SYS_GETPID, 0, 0, 0) as u64, signal as u64, 0);
    }
    let shared = Shared::new()?;
    let pid = child(|| {
        // On its own stack, one call inside the other: it has to be deep.
        handle(SIGHUP, again as *const () as usize as u64, SA_NODEFER);
        shared.word(1).store(1, Ordering::Release);
        let me = call(SYS_GETPID, 0, 0, 0) as u64;
        loop {
            call(SYS_KILL, me, SIGHUP, 0);
        }
    })?;
    while shared.word(1).load(Ordering::Acquire) == 0 {
        millis(1);
    }
    millis(50);
    call(SYS_KILL, pid, SIGKILL, 0);
    let status = end_of(pid, 5).map_err(|why| format!("kill -9 of a program that calls itself: {why}"))?;
    // Its stack may have ended first.
    if matches!(status & 0x7f, 9 | 11) { Ok(()) } else { Err(format!("kill -9 of a program that calls itself: {status:#x}")) }
}

/// A helper that must not outlive its master.
fn the_end_of_the_master() -> Answer {
    let shared = Shared::new()?;
    let master = child(|| {
        let helper = child(|| {
            call(SYS_PRCTL, PR_SET_PDEATHSIG, SIGKILL, 0);
            loop {
                shared.word(2).fetch_add(1, Ordering::Relaxed);
                millis(5);
            }
        });
        millis(100);
        i32::from(helper.is_err())
    })?;
    end_of(master, 10)?;
    millis(200);
    let count = shared.word(2).load(Ordering::Relaxed);
    millis(300);
    if count == 0 || shared.word(2).load(Ordering::Relaxed) != count { Err("a helper goes on without its master (PR_SET_PDEATHSIG)".into()) } else { Ok(()) }
}

/// The limits that a program gives itself hold.
fn limits_hold() -> Answer {
    const NOFILE: u64 = 7;
    const AS: u64 = 9;
    ends_with("RLIMIT_NOFILE", 0, || {
        let limit = [64u64, 64];
        if call(SYS_SETRLIMIT, NOFILE, limit.as_ptr() as u64, 0) != 0 {
            return 1;
        }
        let opened = (0..200).filter(|_| call(SYS_OPEN, c"/dev/null".as_ptr() as u64, O_RDONLY, 0) >= 0).count();
        let mut found = [0u64; 2];
        call(SYS_GETRLIMIT, NOFILE, found.as_mut_ptr() as u64, 0);
        // The children have the same.
        let theirs = child(|| i32::from(call(SYS_OPEN, c"/dev/null".as_ptr() as u64, O_RDONLY, 0) >= 0)).map(wait);
        if opened > 64 { 2 } else if found != limit { 3 } else if theirs != Ok(0) { 4 } else { 0 }
    })?;
    ends_with("RLIMIT_NPROC", 0, || {
        const NPROC: u64 = 6;
        let limit = [1u64; 2];
        if call(SYS_SETRLIMIT, NPROC, limit.as_ptr() as u64, 0) != 0 {
            return 1;
        }
        // Its user runs this one already, and the shell.
        let made = child(|| 0).map(wait).is_ok();
        let raised = [2u64; 2];
        let is_root = call(SYS_GETEUID, 0, 0, 0) == 0;
        let may_raise = call(SYS_SETRLIMIT, NPROC, raised.as_ptr() as u64, 0) == 0;
        if made { 2 } else if may_raise && !is_root { 3 } else { 0 }
    })?;
    ends_with("RLIMIT_AS", 0, || {
        let limit = [256u64 << 20; 2];
        // Either it is kept, or the program is told that it is not.
        if call(SYS_SETRLIMIT, AS, limit.as_ptr() as u64, 0) != 0 {
            return 0;
        }
        // SAFETY: a new mapping.
        i32::from(unsafe { syscall6(SYS_MMAP, 0, 1 << 30, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, u64::MAX, 0) } > 0)
    })
}

/// The time that a program has used.
fn time_is_counted() -> Answer {
    ends_with("CLOCK_PROCESS_CPUTIME_ID", 0, || {
        let used = || {
            let mut time = [0u64; 2];
            call(SYS_CLOCK_GETTIME, 2, time.as_mut_ptr() as u64, 0);
            time[0] * 1000 + time[1] / 1_000_000
        };
        let before = used();
        let began = Instant::now();
        while began.elapsed() < Duration::from_millis(400) {
            std::hint::spin_loop();
        }
        let after = used();
        millis(400);
        let asleep = used() - after;
        if after - before < 100 || after - before > 900 { 1 } else if asleep > 200 { 2 } else { 0 }
    })
}

/// `int3` is a signal like the others, and a call that a signal cuts goes on when the program asked for it.
fn traps_and_restarts() -> Answer {
    static TRAPS: AtomicU64 = AtomicU64::new(0);
    extern "C" fn count(_: i32) {
        TRAPS.fetch_add(1, Ordering::Relaxed);
    }
    ends_with("int3 with a handler", 0, || {
        handle(SIGTRAP, count as *const () as usize as u64, 0);
        // SAFETY: the handler comes back after the instruction.
        unsafe { std::arch::asm!("int3") };
        i32::from(TRAPS.load(Ordering::Relaxed) != 1)
    })?;
    let status = end_of(child(|| {
        // SAFETY: it ends the program.
        unsafe { std::arch::asm!("int3") };
        0
    })?, 10)?;
    if status & 0x7f != SIGTRAP as i32 {
        return Err(format!("int3 without a handler: status {status:#x}"));
    }
    ends_with("SA_RESTART", 0, || {
        handle(SIGALRM, count as *const () as usize as u64, SA_RESTART);
        let mut ends = [0i32; 2];
        call(SYS_PIPE2, ends.as_mut_ptr() as u64, 0, 0);
        let writer = child(|| {
            millis(400);
            i32::from(call(SYS_WRITE, ends[1] as u64, c"x".as_ptr() as u64, 1) != 1)
        });
        let every = [0u64, 20_000, 0, 20_000];
        call(SYS_SETITIMER, 0, every.as_ptr() as u64, 0);
        let mut byte = 0u8;
        let got = call(SYS_READ, ends[0] as u64, &raw mut byte as u64, 1);
        i32::from(got != 1 || writer.is_err() || TRAPS.load(Ordering::Relaxed) < 3)
    })
}

/// Who may start what, when one user wants everything: the others still can.
fn a_bomb_of_one_user_leaves_room() -> Answer {
    const BOMBER: u64 = 1003;
    const OTHER: u64 = 1004;
    let become_user = |user: u64| call(SYS_SETGID, user, 0, 0) == 0 && call(SYS_SETUID, user, 0, 0) == 0;
    let shared = Shared::new()?;
    let bomb = child(|| {
        if !become_user(BOMBER) {
            return 1;
        }
        // The children only sleep: nobody ends before the order. On a slow computer, it comes before all are there: those that
        // it would go on to start would end at once.
        let is_over = || shared.word(3).load(Ordering::Acquire) != 0;
        while !is_over() {
            let started = child(|| {
                while !is_over() {
                    millis(500);
                }
                0
            });
            if started.is_err() {
                break;
            }
            shared.word(4).fetch_add(1, Ordering::Relaxed);
        }
        shared.word(5).store(1, Ordering::Release);
        while shared.word(3).load(Ordering::Acquire) == 0 {
            millis(20);
        }
        while wait4(u64::MAX, 0).0 > 0 {}
        0
    })?;
    let limit = Instant::now() + Duration::from_secs(60);
    while shared.word(5).load(Ordering::Acquire) == 0 && Instant::now() < limit {
        millis(20);
    }
    let started = shared.word(4).load(Ordering::Relaxed);
    let other = child(|| {
        if !become_user(OTHER) {
            return 1;
        }
        (0..60).filter(|_| child(|| 0).map(wait) != Ok(0)).count() as i32
    });
    shared.word(3).store(1, Ordering::Release);
    let other = other.map(wait);
    let began = Instant::now();
    end_of(bomb, 100)?;
    println!("VAR-51: {started} programs of one user, gone in {} ms", began.elapsed().as_millis());
    if other != Ok(0) {
        return Err(format!("one user has {started} programs, and another one cannot start any: {other:?}"));
    }
    Ok(())
}

const PARTS: &[(&str, fn() -> Answer)] = &[
    ("last", the_last_ones_live_too),
    ("line", a_long_line_of_waiters),
    ("stop", those_that_stop_waiting),
    ("default", the_default_of_each_signal),
    ("look", a_look_at_a_child),
    ("bury", children_nobody_wants_to_bury),
    ("exec", execve_among_threads),
    ("refused", refused_threads_cost_nothing),
    ("order", nothing_goes_before_an_order_to_end),
    ("master", the_end_of_the_master),
    ("limits", limits_hold),
    ("time", time_is_counted),
    ("traps", traps_and_restarts),
    ("bomb", a_bomb_of_one_user_leaves_room),
];

pub fn run() -> Answer {
    run_parts(PARTS, "var51-parts")
}

/// All the parts, or those of `EXO_PARTS`: each failure is told, and the others still run.
pub fn run_parts(parts: &[(&str, fn() -> Answer)], _name: &str) -> Answer {
    let asked = std::env::var("EXO_PARTS").unwrap_or_default();
    let mut wrong = Vec::new();
    for (name, part) in parts {
        if !asked.is_empty() && !asked.split(',').any(|one| one == *name) {
            continue;
        }
        let began = Instant::now();
        let answer = part();
        println!("  {name}: {} ({} ms)", answer.as_ref().map_or("wrong", |()| "right"), began.elapsed().as_millis());
        wrong.extend(answer.err());
    }
    if wrong.is_empty() { Ok(()) } else { Err(wrong.join("; ")) }
}
