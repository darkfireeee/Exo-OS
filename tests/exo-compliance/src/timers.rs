//! Timers, waits for a signal, `signalfd`, `pidfd` and the clock, used well and badly.

use crate::raw::*;
use exo_abi::errno::{EFAULT, EINTR, ESRCH};
use exo_abi::numbers::*;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

const MS: i64 = 1_000_000;
const SIGALRM: u64 = 14;
const ONLY_ONCE: [i64; 2] = [0, 0];
const POLLIN: i16 = 1;

static ALARMS: AtomicUsize = AtomicUsize::new(0);

extern "C" fn count(_signal: i32) {
    ALARMS.fetch_add(1, Ordering::SeqCst);
}

fn expect(what: &str, got: i64, wanted: i64) -> Result<(), String> {
    if got == wanted { Ok(()) } else { Err(format!("{what}: {got} instead of {wanted}")) }
}

fn call(nr: u64, a: u64, b: u64, c: u64, d: u64) -> i64 {
    // SAFETY: the kernel checks every pointer: some are bad on purpose.
    unsafe { syscall4(nr, a, b, c, d) }
}

fn handle(signal: u64) -> Result<(), String> {
    let action = KernelSigAction {
        sa_handler: count as *const () as usize as u64,
        sa_flags: SA_RESTORER,
        sa_restorer: sigreturn_trampoline as *const () as usize as u64,
        sa_mask: 0,
    };
    expect("rt_sigaction", call(SYS_RT_SIGACTION, signal, &action as *const _ as u64, 0, 8), 0)
}

/// Blocks or unblocks one signal, and returns the former mask.
fn mask(how: u64, signal: u64) -> u64 {
    let (set, mut before) = (1u64 << (signal - 1), 0u64);
    call(SYS_RT_SIGPROCMASK, how, &set as *const _ as u64, &mut before as *mut _ as u64, 8);
    before
}

/// Interval, then first turn, in nanoseconds.
fn start(nr: u64, id: u64, flags: u64, interval: i64, first: i64) -> i64 {
    let time = |ns: i64| [ns / 1_000_000_000, ns % 1_000_000_000];
    let spec = [time(interval), time(first)];
    call(nr, id, flags, &spec as *const _ as u64, 0)
}

fn poll(fd: i64, wait: Duration) -> bool {
    #[repr(C)]
    struct PollFd {
        fd: i32,
        events: i16,
        revents: i16,
    }
    let mut asked = PollFd { fd: fd as i32, events: POLLIN, revents: 0 };
    call(SYS_POLL, &mut asked as *mut _ as u64, 1, wait.as_millis() as u64, 0) == 1 && asked.revents & POLLIN != 0
}

fn read_count(fd: i64) -> Result<u64, i64> {
    let mut turns = 0u64;
    match call(SYS_READ, fd as u64, &mut turns as *mut _ as u64, 8, 0) {
        8 => Ok(turns),
        errno => Err(errno),
    }
}

fn timerfd() -> Result<(), String> {
    const NONBLOCK: u64 = 0o4000;
    let fd = call(SYS_TIMERFD_CREATE, 1, 0, 0, 0);
    if fd < 0 {
        return Err(format!("timerfd_create: {fd}"));
    }
    let began = Instant::now();
    expect("timerfd_settime", start(SYS_TIMERFD_SETTIME, fd as u64, 0, 0, 50 * MS), 0)?;
    if poll(fd, Duration::ZERO) || !poll(fd, Duration::from_secs(5)) || began.elapsed() < Duration::from_millis(50) {
        return Err(format!("poll on a timer of 50 ms ended after {:?}", began.elapsed()));
    }
    expect("one turn", read_count(fd).unwrap_or(0) as i64, 1)?;
    // The read itself waits.
    let began = Instant::now();
    start(SYS_TIMERFD_SETTIME, fd as u64, 0, 0, 30 * MS);
    expect("blocking read", read_count(fd).unwrap_or(0) as i64, 1)?;
    if !(Duration::from_millis(30)..Duration::from_secs(3)).contains(&began.elapsed()) {
        return Err(format!("a read of 30 ms took {:?}", began.elapsed()));
    }
    // A billion turns a second: counted, not suffered.
    start(SYS_TIMERFD_SETTIME, fd as u64, 0, 1, 1);
    std::thread::sleep(Duration::from_millis(100));
    let turns = read_count(fd).unwrap_or(0);
    if turns < 90_000_000 {
        return Err(format!("{turns} turns of 1 ns in 100 ms"));
    }
    start(SYS_TIMERFD_SETTIME, fd as u64, 0, 0, 0);
    let other = call(SYS_TIMERFD_CREATE, 1, NONBLOCK, 0, 0);
    expect("stopped timer", read_count(other).err().unwrap_or(0), EAGAIN)?;
    expect("unknown clock", call(SYS_TIMERFD_CREATE, 55, 0, 0, 0), EINVAL)?;
    expect("unknown flag", call(SYS_TIMERFD_CREATE, 1, 1, 0, 0), EINVAL)?;
    expect("not a timer", start(SYS_TIMERFD_SETTIME, 1, 0, 0, 5), EINVAL)?;
    expect("bad pointer", call(SYS_TIMERFD_SETTIME, fd as u64, 0, 0xFFFF_8000_0000_0000, 0), EFAULT)?;
    expect("negative time", start(SYS_TIMERFD_SETTIME, fd as u64, 0, 0, -5 * MS), EINVAL)?;
    call(SYS_CLOSE, other as u64, 0, 0, 0);
    call(SYS_CLOSE, fd as u64, 0, 0, 0);
    Ok(())
}

fn signals() -> Result<(), String> {
    let me = call(SYS_GETPID, 0, 0, 0, 0) as u64;
    let set = 1u64 << (SIGUSR1 - 1);
    let set_ptr = &set as *const _ as u64;
    mask(SIG_BLOCK, SIGUSR1);
    let fd = call(SYS_SIGNALFD4, u64::MAX, set_ptr, 8, 0o4000);
    let mut about = [0u32; 32];
    let about_ptr = about.as_mut_ptr() as u64;
    expect("signalfd without a signal", call(SYS_READ, fd as u64, about_ptr, 128, 0), EAGAIN)?;
    call(SYS_KILL, me, SIGUSR1, 0, 0);
    let mut waiting = 0u64;
    expect("rt_sigpending", call(SYS_RT_SIGPENDING, &mut waiting as *mut _ as u64, 8, 0, 0), 0)?;
    if waiting != set || !poll(fd, Duration::from_secs(2)) {
        return Err(format!("pending {waiting:#x}, and signalfd not ready"));
    }
    expect("signalfd", call(SYS_READ, fd as u64, about_ptr, 128, 0), 128)?;
    expect("signal read", about[0].into(), SIGUSR1 as i64)?;
    expect("read twice", call(SYS_READ, fd as u64, about_ptr, 128, 0), EAGAIN)?;
    call(SYS_CLOSE, fd as u64, 0, 0, 0);

    let short = [0i64, 40 * MS];
    let began = Instant::now();
    expect("sigtimedwait alone", call(SYS_RT_SIGTIMEDWAIT, set_ptr, 0, &short as *const _ as u64, 8), EAGAIN)?;
    if began.elapsed() < Duration::from_millis(40) {
        return Err("sigtimedwait came back early".into());
    }
    call(SYS_KILL, me, SIGUSR1, 0, 0);
    expect("sigtimedwait", call(SYS_RT_SIGTIMEDWAIT, set_ptr, 0, 0, 8), SIGUSR1 as i64)?;
    mask(SIG_UNBLOCK, SIGUSR1);

    // The usual pattern: blocked all the time, except while waiting.
    handle(SIGALRM)?;
    mask(SIG_BLOCK, SIGALRM);
    ALARMS.store(0, Ordering::SeqCst);
    let soon = [ONLY_ONCE, [0, 20_000]]; // microseconds
    expect("setitimer", call(SYS_SETITIMER, 0, &soon as *const _ as u64, 0, 0), 0)?;
    std::thread::sleep(Duration::from_millis(60));
    expect("blocked alarm", ALARMS.load(Ordering::SeqCst) as i64, 0)?;
    let nothing = 0u64;
    expect("sigsuspend", call(SYS_RT_SIGSUSPEND, &nothing as *const _ as u64, 8, 0, 0), EINTR)?;
    expect("handler of sigsuspend", ALARMS.load(Ordering::SeqCst) as i64, 1)?;
    call(SYS_SETITIMER, 0, &soon as *const _ as u64, 0, 0);
    let long = [5i64, 0];
    // SAFETY: no descriptor, a time and a mask that live long enough.
    let rc = unsafe { syscall5(SYS_PPOLL, 0, 0, &long as *const _ as u64, &nothing as *const _ as u64, 8) };
    expect("ppoll", rc, EINTR)?;
    expect("handler of ppoll", ALARMS.load(Ordering::SeqCst) as i64, 2)?;
    if mask(SIG_UNBLOCK, SIGALRM) & 1 << (SIGALRM - 1) == 0 {
        return Err("the mask did not come back".into());
    }
    expect("alarm", call(SYS_ALARM, 100, 0, 0, 0), 0)?;
    expect("alarm stopped", call(SYS_ALARM, 0, 0, 0, 0), 100)
}

fn flood_of_timers() -> Result<(), String> {
    handle(SIGUSR1)?;
    ALARMS.store(0, Ordering::SeqCst);
    let mut timers = Vec::new();
    loop {
        let (event, mut id) = ([0u32, 0, SIGUSR1 as u32, 0], -1i32);
        match call(SYS_TIMER_CREATE, 1, &event as *const _ as u64, &mut id as *mut _ as u64, 0) {
            0 => timers.push(id as u64),
            errno => break expect("too many timers", errno, EAGAIN)?,
        }
        expect("timer_settime", start(SYS_TIMER_SETTIME, id as u64, 0, 1, 1), 0)?;
    }
    let began = Instant::now();
    let mut rounds = 0u32;
    while began.elapsed() < Duration::from_millis(500) {
        rounds += 1;
        std::hint::black_box(rounds);
    }
    let (hits, count) = (ALARMS.load(Ordering::SeqCst), timers.len());
    for id in timers {
        expect("timer_delete", call(SYS_TIMER_DELETE, id, 0, 0, 0), 0)?;
        expect("deleted twice", call(SYS_TIMER_DELETE, id, 0, 0, 0), EINVAL)?;
    }
    if hits == 0 || rounds < 1000 {
        return Err(format!("{count} timers: {hits} signals, {rounds} rounds of the program"));
    }
    Ok(())
}

fn pidfd() -> Result<(), String> {
    const SIGKILL: u64 = 9;
    let sleeper = || {
        let child = unsafe { syscall0(SYS_FORK) };
        if child == 0 {
            loop {
                call(SYS_PAUSE, 0, 0, 0, 0);
            }
        }
        child as u64
    };
    let child = sleeper();
    let fd = call(SYS_PIDFD_OPEN, child, 0, 0, 0);
    if fd < 0 || poll(fd, Duration::from_millis(30)) {
        return Err(format!("pidfd_open: {fd}, or the child looks dead"));
    }
    expect("pidfd_send_signal", call(SYS_PIDFD_SEND_SIGNAL, fd as u64, SIGKILL, 0, 0), 0)?;
    if !poll(fd, Duration::from_secs(5)) {
        return Err("the end of the child was not seen".into());
    }
    call(SYS_WAIT4, child, 0, 0, 0);
    // Another process with the same number, if there is one, is not reached.
    for _ in 0..40 {
        let other = sleeper();
        let through_the_old_one = call(SYS_PIDFD_SEND_SIGNAL, fd as u64, SIGKILL, 0, 0);
        let alive = call(SYS_KILL, other, 0, 0, 0);
        call(SYS_KILL, other, SIGKILL, 0, 0);
        call(SYS_WAIT4, other, 0, 0, 0);
        expect("signal to the dead", through_the_old_one, ESRCH)?;
        expect("another process", alive, 0)?;
    }
    call(SYS_CLOSE, fd as u64, 0, 0, 0);
    expect("nobody", call(SYS_PIDFD_OPEN, 4_000_000, 0, 0, 0), ESRCH)
}

fn clock() -> Result<(), String> {
    let now = || {
        let mut time = [0i64; 2];
        call(SYS_CLOCK_GETTIME, 0, time.as_mut_ptr() as u64, 0, 0);
        time[0]
    };
    let before = now();
    let child = unsafe { syscall0(SYS_FORK) };
    if child == 0 {
        call(SYS_SETUID, 1234, 0, 0, 0);
        let refused = call(SYS_CLOCK_SETTIME, 0, &[5i64, 0] as *const _ as u64, 0, 0) == EPERM;
        call(SYS_EXIT, if refused { 0 } else { 1 }, 0, 0, 0);
    }
    let mut status = -1i32;
    call(SYS_WAIT4, child as u64, &mut status as *mut _ as u64, 0, 0);
    expect("the clock set by another user", status.into(), 0)?;
    expect("clock_settime", call(SYS_CLOCK_SETTIME, 0, &[before + 3600, 0] as *const _ as u64, 0, 0), 0)?;
    let moved = now() - before;
    call(SYS_CLOCK_SETTIME, 0, &[now() - 3600, 0] as *const _ as u64, 0, 0);
    if !(3600..3605).contains(&moved) || !(0..10).contains(&(now() - before)) {
        return Err(format!("the clock moved by {moved} s"));
    }
    expect("the monotonic clock", call(SYS_CLOCK_SETTIME, 1, &[5i64, 0] as *const _ as u64, 0, 0), EINVAL)
}

pub fn run() -> Result<(), String> {
    let mut wrong = Vec::new();
    for (name, part) in [
        ("timerfd", timerfd as fn() -> Result<(), String>),
        ("signals", signals),
        ("timers", flood_of_timers),
        ("pidfd", pidfd),
        ("clock", clock),
    ] {
        if let Err(why) = part() {
            wrong.push(format!("{name}: {why}"));
        }
    }
    if wrong.is_empty() { Ok(()) } else { Err(wrong.join("; ")) }
}
