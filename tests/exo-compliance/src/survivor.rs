//! A program that goes on while the kernel under it is replaced (`scripts/qemu/run_replace_check.py`).
//!
//! It looks at all that a program has, again and again: every register of its threads, those of floating point, its memory and that
//! of its child since a `fork`, its files and where it is in them, who it is, what it does for signals, the time, and the programs that
//! work with it (`relatives.rs`). None of this says that the kernel has changed: a single difference is a failure.

use crate::cores::{call, child, wait};
use crate::raw::*;
use crate::registers::hold;
use crate::relatives;
use exo_abi::numbers::*;
use std::cell::Cell;
use std::fs::File;
use std::io::{Seek, Write};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime};

const SIGUSR1: u64 = 10;
const SIGUSR2: u64 = 12;
const PAGE: u64 = 4096;
const EIO: i64 = -5;
/// What the child answers once all was right for it.
pub const RIGHT: i32 = 7;

static SIGNALS: AtomicU64 = AtomicU64::new(0);
pub static IS_OVER: AtomicBool = AtomicBool::new(false);

thread_local! {
    static OWN: Cell<u64> = const { Cell::new(0) };
}

extern "C" fn one_more(_signal: i32) {
    SIGNALS.fetch_add(1, SeqCst);
}

extern "C" fn end(_signal: i32) {
    IS_OVER.store(true, SeqCst);
}

pub fn handle(signal: u64, handler: extern "C" fn(i32)) -> Result<(), String> {
    let action = KernelSigAction {
        sa_handler: handler as *const () as u64,
        sa_flags: SA_RESTORER,
        sa_restorer: sigreturn_trampoline as *const () as usize as u64,
        sa_mask: 0,
    };
    // SAFETY: `action` is complete, and lives during the call.
    let status = unsafe { syscall4(SYS_RT_SIGACTION, signal, &raw const action as u64, 0, 8) };
    if status == 0 { Ok(()) } else { Err(format!("rt_sigaction: {status}")) }
}

/// Puts a number in each of the sixteen registers of floating point, works for a while without the kernel, and looks at them.
fn hold_floating(turns: u64, seed: u64) -> bool {
    let given: [[u64; 2]; 16] = std::array::from_fn(|i| [seed + i as u64, !(seed * 31 + i as u64)]);
    let mut found = [[0u64; 2]; 16];
    // SAFETY: reads and writes the two arrays only, and every register is declared as lost.
    unsafe {
        std::arch::asm!(
            "movups xmm0, [{a}]", "movups xmm1, [{a} + 16]", "movups xmm2, [{a} + 32]", "movups xmm3, [{a} + 48]",
            "movups xmm4, [{a} + 64]", "movups xmm5, [{a} + 80]", "movups xmm6, [{a} + 96]", "movups xmm7, [{a} + 112]",
            "movups xmm8, [{a} + 128]", "movups xmm9, [{a} + 144]", "movups xmm10, [{a} + 160]", "movups xmm11, [{a} + 176]",
            "movups xmm12, [{a} + 192]", "movups xmm13, [{a} + 208]", "movups xmm14, [{a} + 224]", "movups xmm15, [{a} + 240]",
            "2:", "dec {n}", "jnz 2b",
            "movups [{b}], xmm0", "movups [{b} + 16], xmm1", "movups [{b} + 32], xmm2", "movups [{b} + 48], xmm3",
            "movups [{b} + 64], xmm4", "movups [{b} + 80], xmm5", "movups [{b} + 96], xmm6", "movups [{b} + 112], xmm7",
            "movups [{b} + 128], xmm8", "movups [{b} + 144], xmm9", "movups [{b} + 160], xmm10", "movups [{b} + 176], xmm11",
            "movups [{b} + 192], xmm12", "movups [{b} + 208], xmm13", "movups [{b} + 224], xmm14", "movups [{b} + 240], xmm15",
            a = in(reg) given.as_ptr(), b = in(reg) found.as_mut_ptr(), n = inout(reg) turns => _,
            out("xmm0") _, out("xmm1") _, out("xmm2") _, out("xmm3") _, out("xmm4") _, out("xmm5") _, out("xmm6") _, out("xmm7") _,
            out("xmm8") _, out("xmm9") _, out("xmm10") _, out("xmm11") _, out("xmm12") _, out("xmm13") _, out("xmm14") _, out("xmm15") _,
        );
    }
    given == found
}

/// Memory whose content says where it is.
struct Memory(Vec<u64>);

impl Memory {
    fn new() -> Self {
        Self((0..(1u64 << 20) / 8).map(|i| i ^ 0x5A5A).collect())
    }

    fn check(&self, turn: u64) -> Result<(), String> {
        let wrong = self.0.iter().enumerate().position(|(i, &word)| word != (i as u64 ^ 0x5A5A) + turn);
        wrong.map_or(Ok(()), |at| Err(format!("word {at} of the memory holds {:#x} in turn {turn}", self.0[at])))
    }

    fn change(&mut self) {
        self.0.iter_mut().for_each(|word| *word += 1);
    }
}

/// On the terminal, and in the journal of the kernel: the terminal has changed as well.
pub fn say(line: &str) {
    exo_log_line(&format!("survivor: {line}"));
    println!("survivor: {line}");
}

/// Calls to which the kernel has answered that it could not do its work (`EIO`): it says so when it does not know how far a call had
/// gone, and the program can ask again. This is no difference, but it is told at the end.
static REFUSED: AtomicU64 = AtomicU64::new(0);

/// A call that only looks, or for which twice is the same as once.
fn ask(number: u64, a: u64, b: u64, c: u64) -> i64 {
    match call(number, a, b, c) {
        EIO => {
            REFUSED.fetch_add(1, SeqCst);
            call(number, a, b, c)
        }
        answer => answer,
    }
}

/// Who it is, as the kernel says.
fn identity() -> Vec<i64> {
    let mut limit = [0u64; 2];
    // How many files it may have.
    let has_limit = ask(SYS_GETRLIMIT, 7, limit.as_mut_ptr() as u64, 0);
    let mask = ask(SYS_UMASK, 0o27, 0, 0);
    let mut said: Vec<i64> = [SYS_GETPID, SYS_GETUID, SYS_GETEUID, SYS_GETGID, SYS_GETEGID].map(|number| ask(number, 0, 0, 0)).into();
    said.extend([ask(SYS_GETPGID, 0, 0, 0), ask(SYS_GETSID, 0, 0, 0), mask, has_limit, limit[0] as i64, limit[1] as i64]);
    said
}

/// Its own copy of the memory, that its parent changes meanwhile.
fn child_goes_on(memory: &mut Memory) -> i32 {
    let mut turn = 0;
    while !IS_OVER.load(SeqCst) {
        if let Err(why) = memory.check(turn) {
            say(&format!("WRONG: the child: {why}"));
            return 1;
        }
        memory.change();
        turn += 1;
        std::thread::sleep(Duration::from_millis(3));
    }
    RIGHT
}

fn go_on(path: &str, turns: u64) -> Result<(), String> {
    std::panic::set_hook(Box::new(|why| exo_log_line(&format!("survivor: WRONG: a panic: {why}"))));
    let text = |error: std::io::Error| format!("{path}: {error}");
    handle(SIGUSR1, one_more)?;
    handle(SIGUSR2, end)?;
    call(SYS_UMASK, 0o27, 0, 0);
    let mut memory = Memory::new();
    let copy = child(|| child_goes_on(&mut memory))?;
    let (by_pipes, pipe, through_pipes) = relatives::talk(false)?;
    let (by_socket, socket, through_a_socket) = relatives::talk(true)?;
    let (in_memory, through_memory) = relatives::share(None)?;
    let (in_a_file, through_a_file) = relatives::share(Some(&format!("{path}.memory")))?;
    let alarmed = relatives::alarmed()?;
    relatives::send_for_later()?;

    // A page that it has closed for itself.
    // SAFETY: a new mapping, that nothing else uses.
    let closed = unsafe { syscall6(SYS_MMAP, 0, PAGE, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, u64::MAX, 0) } as u64;
    // SAFETY: the page above.
    unsafe { (closed as *mut u64).write_volatile(0xC105_ED) };
    if call(SYS_MPROTECT, closed, PAGE, 0) != 0 {
        return Err("mprotect".into());
    }

    let is_over = Arc::new(AtomicBool::new(false));
    let wrong = Arc::new(Mutex::new(Vec::<String>::new()));
    let (ball, bell) = (Arc::new(Mutex::new(0u64)), Arc::new(Condvar::new()));
    let start = |name: &'static str, mut work: Box<dyn FnMut(u64) -> bool + Send>| {
        let (is_over, wrong) = (is_over.clone(), wrong.clone());
        std::thread::spawn(move || {
            let mut turn = 0;
            OWN.set(name.len() as u64);
            while !is_over.load(SeqCst) {
                if !work(turn) || OWN.get() != name.len() as u64 {
                    wrong.lock().unwrap().push(format!("{name}, in turn {turn}"));
                    break;
                }
                turn += 1;
            }
            turn
        })
    };
    let player = |mine: u64| -> Box<dyn FnMut(u64) -> bool + Send> {
        let (ball, bell, is_over) = (ball.clone(), bell.clone(), is_over.clone());
        Box::new(move |turn| {
            let mut count = ball.lock().unwrap();
            while *count % 2 != mine {
                if is_over.load(SeqCst) {
                    return true;
                }
                // The last answer may come before this one waits for it.
                count = bell.wait_timeout(count, Duration::from_millis(500)).unwrap().0;
            }
            let is_right = *count == 2 * turn + mine;
            *count += 1;
            bell.notify_all();
            is_right
        })
    };
    let threads = [
        start("registers", Box::new(|_| hold(300_000).is_none())),
        start("floating point", Box::new(|turn| hold_floating(300_000, turn))),
        start("sleep", Box::new(|_| {
            let began = Instant::now();
            std::thread::sleep(Duration::from_millis(4));
            began.elapsed() >= Duration::from_millis(4)
        })),
        start("the first of two that answer each other", player(0)),
        start("the second one", player(1)),
        start("pipes", through_pipes),
        start("a connection", through_a_socket),
        start("memory that two programs have", through_memory),
        start("a file that two programs have in memory", through_a_file),
        start("children", Box::new(relatives::has_children)),
    ];

    let mut file = File::create(path).map_err(text)?;
    let mut again = file.try_clone().map_err(text)?;
    let before = identity();
    let (mut last, mut date) = (Instant::now(), SystemTime::now());
    say("ready");
    let mut written = String::new();
    for turn in 0..turns {
        memory.check(turn)?;
        memory.change();
        // Both have the same place in the file.
        let line = format!("{turn}\n");
        [&mut file, &mut again][turn as usize % 2].write_all(line.as_bytes()).map_err(text)?;
        written += &line;
        if turn % 16 == 0 && file.stream_position().map_err(text)? != written.len() as u64 {
            return Err(format!("its place in the file, in turn {turn}"));
        }
        let now = identity();
        if now != before {
            return Err(format!("who it is, in turn {turn}: {before:?}, then {now:?}"));
        }
        call(SYS_KILL, before[0] as u64, SIGUSR1, 0);
        let (signals, wanted) = (SIGNALS.load(SeqCst), turn + 1);
        if signals != wanted {
            return Err(format!("signals: {signals} of {wanted}"));
        }
        let (then, day) = (Instant::now(), SystemTime::now());
        // The clock of the machine only counts seconds.
        if then < last || day + Duration::from_secs(2) < date {
            return Err(format!("the time goes back, in turn {turn}: {last:?} then {then:?}, {date:?} then {day:?}"));
        }
        (last, date) = (then, day);
        std::thread::sleep(Duration::from_millis(5));
    }

    is_over.store(true, SeqCst);
    let count = |thread: std::thread::JoinHandle<u64>| {
        bell.notify_all();
        thread.join().unwrap_or(0)
    };
    let done = threads.map(count);
    if let Some(what) = wrong.lock().unwrap().first() {
        return Err(what.clone());
    }
    if done.contains(&0) {
        return Err(format!("a thread has done nothing: {done:?}"));
    }
    if call(SYS_MPROTECT, closed, PAGE, PROT_READ) != 0 {
        return Err("mprotect, at the end".into());
    }
    // SAFETY: the page that can be read again.
    if unsafe { (closed as *const u64).read_volatile() } != 0xC105_ED {
        return Err("the page that was closed".into());
    }
    relatives::take_what_waited()?;
    // The last ones first: each of them has the pipes and the connection of those before it.
    for (name, pid, end) in [
        ("with a timer", alarmed, None), ("that has a file in memory", in_a_file, None), ("that has memory with it", in_memory, None),
        ("of the connection", by_socket, Some(socket)), ("of the pipes", by_pipes, Some(pipe)), ("that has a copy of its memory", copy, None),
    ] {
        end.map_or_else(|| call(SYS_KILL, pid, SIGUSR2, 0), |end| call(SYS_CLOSE, end, 0, 0));
        let status = wait(pid);
        if status != i64::from(RIGHT) << 8 {
            return Err(format!("the child {name}: status {status:#x}"));
        }
    }
    let found = std::fs::read_to_string(path).map_err(text)?;
    if found != written {
        let at = found.bytes().zip(written.bytes()).take_while(|(a, b)| a == b).count();
        return Err(format!("the file: {} bytes of {}, the same up to {at}", found.len(), written.len()));
    }
    Ok(())
}

pub fn run(path: &str, turns: u64) -> i32 {
    let result = go_on(path, turns);
    match &result {
        Ok(()) => say(&format!("all is right, {} calls were made again by the program", REFUSED.load(SeqCst))),
        Err(why) => say(&format!("WRONG: {why}")),
    }
    i32::from(result.is_err())
}
