//! The other programs of `survivor.rs`: each one works with it through one thing of the kernel (a pipe, a connection, pages that both
//! have, the end of a child), and both check all that they are given. That the kernel is replaced under them changes nothing of it.

use crate::cores::{call, child, wait};
use crate::raw::*;
use crate::survivor::{handle, say, IS_OVER, RIGHT};
use exo_abi::numbers::*;
use std::fs::File;
use std::io::Read;
use std::os::fd::AsRawFd;
use std::sync::atomic::{AtomicU64, Ordering::SeqCst};
use std::time::{Duration, Instant};

const EINTR: i64 = -4;
const SIGALRM: u64 = 14;
/// It waits, blocked, from the start to the end.
const WAITS: u64 = 40;
const HOW_MANY: u64 = 3;

/// What a thread of the survivor does again and again. `false` if something was wrong.
pub type Work = Box<dyn FnMut(u64) -> bool + Send>;

fn wrong(why: &str) -> i32 {
    say(&format!("WRONG: {why}"));
    1
}

/// All of `bytes`, in as many calls as it takes.
fn send(to: u64, bytes: &[u8]) -> Result<(), i64> {
    let mut sent = 0;
    while sent < bytes.len() {
        match call(SYS_WRITE, to, bytes[sent..].as_ptr() as u64, (bytes.len() - sent) as u64) {
            size @ 1.. => sent += size as usize,
            EINTR => {}
            other => return Err(other),
        }
    }
    Ok(())
}

/// `Ok(false)`: nobody will send anything more.
fn receive(from: u64, bytes: &mut [u8]) -> Result<bool, i64> {
    let mut received = 0;
    while received < bytes.len() {
        match call(SYS_READ, from, bytes[received..].as_mut_ptr() as u64, (bytes.len() - received) as u64) {
            size @ 1.. => received += size as usize,
            0 if received == 0 => return Ok(false),
            EINTR => {}
            other => return Err(other),
        }
    }
    Ok(true)
}

/// The bytes of message `turn`: some go at once, others in several times.
fn message(turn: u64) -> Vec<u8> {
    let size = [64, 1, 4096, 30_000, 7][turn as usize % 5];
    (0..size as u64).map(|i| (turn * 31 + i * 7 + (i >> 8)) as u8).collect()
}

fn answer(bytes: &mut [u8]) {
    bytes.iter_mut().for_each(|byte| *byte = byte.wrapping_mul(3) ^ 0x5A);
}

/// Answers each message, until there are none any more.
fn answers(from: u64, to: u64) -> i32 {
    for turn in 0.. {
        let mut bytes = message(turn);
        match receive(from, &mut bytes) {
            Ok(true) if bytes == message(turn) => {}
            Ok(false) => return RIGHT,
            other => return wrong(&format!("the one that answers, in turn {turn}: {other:?}")),
        }
        answer(&mut bytes);
        if let Err(errno) = send(to, &bytes) {
            return wrong(&format!("the one that answers cannot, in turn {turn}: {errno}"));
        }
    }
    RIGHT
}

/// A program at the other end of two pipes, or of a connection. Its number, the end to close at last, and what to do.
pub fn talk(is_a_socket: bool) -> Result<(u64, u64, Work), String> {
    let (mut a, mut b) = ([0i32; 2], [0i32; 2]);
    let status = if is_a_socket {
        // SAFETY: the kernel writes two numbers.
        unsafe { syscall4(SYS_SOCKETPAIR, 1, 1, 0, a.as_mut_ptr() as u64) }
    } else {
        call(SYS_PIPE, a.as_mut_ptr() as u64, 0, 0) | call(SYS_PIPE, b.as_mut_ptr() as u64, 0, 0)
    };
    if status != 0 {
        return Err(format!("no pipe: {status}"));
    }
    let [a, b] = [a, b].map(|ends| ends.map(|end| end as u64));
    // Those of the child, then its own.
    let (his, own) = if is_a_socket { ([a[1], a[1]], [a[0], a[0]]) } else { ([a[0], b[1]], [b[0], a[1]]) };
    let close = |ends: [u64; 2]| ends.into_iter().for_each(|end| _ = call(SYS_CLOSE, end, 0, 0));
    let pid = child(|| {
        close(own);
        answers(his[0], his[1])
    })?;
    close(his);
    let work = move |turn| {
        let (mut wanted, mut found) = (message(turn), message(turn));
        answer(&mut wanted);
        let result = send(own[1], &found).and_then(|()| receive(own[0], &mut found));
        let is_right = result == Ok(true) && found == wanted;
        if !is_right {
            say(&format!("WRONG: turn {turn} of a talk by {}: {result:?}", if is_a_socket { "a connection" } else { "pipes" }));
        }
        is_right
    };
    Ok((pid, own[1], Box::new(work)))
}

const PAGE: u64 = 4096;
const PAGES: u64 = 40;

/// Pages that this program and its child both have. The first one says whose turn it is.
#[derive(Clone, Copy)]
struct Common(*mut AtomicU64);

// SAFETY: only atomic words, that are there until the end.
unsafe impl Send for Common {}

impl Common {
    fn word(self, at: u64) -> &'static AtomicU64 {
        assert!(at < PAGES * PAGE / 8);
        // SAFETY: inside of the pages, that are never given back.
        unsafe { &*self.0.add(at as usize) }
    }

    /// Another word in each turn, on another page: some of them are touched late.
    fn place(turn: u64) -> u64 {
        let page = 1 + turn * 7 % (PAGES - 1);
        page * PAGE / 8 + turn % 500
    }

    /// `None`: it is over.
    fn wait(self, value: u64) -> Option<()> {
        let began = Instant::now();
        while self.word(0).load(SeqCst) != value {
            if IS_OVER.load(SeqCst) {
                return None;
            }
            if began.elapsed() > Duration::from_secs(60) {
                say(&format!("WRONG: nobody answers in memory: {} for {value}", self.word(0).load(SeqCst)));
                return None;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        Some(())
    }
}

fn answers_in_memory(common: Common) -> i32 {
    for turn in 0u64.. {
        if common.wait(2 * turn + 1).is_none() {
            return if IS_OVER.load(SeqCst) { RIGHT } else { 1 };
        }
        // Those of the last turns, that no later one has written over.
        let is_right = (turn.saturating_sub(30)..turn).all(|turn| common.word(Common::place(turn)).load(SeqCst) == turn * 1000 + 5);
        let word = common.word(Common::place(turn));
        if !is_right || word.load(SeqCst) != turn * 1000 {
            return wrong(&format!("memory that two programs have, in turn {turn}: {}", word.load(SeqCst)));
        }
        word.store(turn * 1000 + 5, SeqCst);
        common.word(0).store(2 * turn + 2, SeqCst);
    }
    RIGHT
}

/// A program that has some pages with this one: those of the file at `path`, or of nothing.
pub fn share(path: Option<&str>) -> Result<(u64, Work), String> {
    let mut file = path.map(|path| File::options().read(true).write(true).create(true).truncate(true).open(path).map_err(|why| format!("{path}: {why}"))).transpose()?;
    if let Some(file) = &file {
        file.set_len(PAGES * PAGE).map_err(|why| format!("set_len: {why}"))?;
    }
    let (flags, fd) = file.as_ref().map_or((MAP_SHARED | MAP_ANONYMOUS, u64::MAX), |file| (MAP_SHARED, file.as_raw_fd() as u64));
    // SAFETY: a new mapping, that nothing else uses.
    let at = unsafe { syscall6(SYS_MMAP, 0, PAGES * PAGE, PROT_READ | PROT_WRITE, flags, fd, 0) };
    if at <= 0 {
        return Err(format!("mmap: {at}"));
    }
    let common = Common(at as *mut AtomicU64);
    let pid = child(|| answers_in_memory(common))?;
    let work = move |turn: u64| {
        let word = common.word(Common::place(turn));
        word.store(turn * 1000, SeqCst);
        common.word(0).store(2 * turn + 1, SeqCst);
        if common.wait(2 * turn + 2).is_none() {
            return IS_OVER.load(SeqCst);
        }
        let mut is_right = word.load(SeqCst) == turn * 1000 + 5;
        // Whoever reads the file sees the same.
        if let Some(file) = file.as_mut().filter(|_| turn % 8 == 0) {
            let mut bytes = Vec::new();
            let is_read = std::io::Seek::rewind(file).and_then(|()| file.read_to_end(&mut bytes)).is_ok();
            let read = bytes.get(Common::place(turn) as usize * 8..).and_then(|bytes| bytes.first_chunk()).map(|word| u64::from_le_bytes(*word));
            is_right &= is_read && bytes.len() as u64 == PAGES * PAGE && read == Some(turn * 1000 + 5);
        }
        is_right
    };
    Ok((pid, Box::new(work)))
}

/// A child that ends at once, and that is only asked for later.
pub fn has_children(turn: u64) -> bool {
    let code = turn as i32 % 100;
    let status = child(|| code).map(|pid| {
        std::thread::sleep(Duration::from_millis(turn % 3 * 10));
        loop {
            match wait(pid) {
                EINTR => {}
                status => break status,
            }
        }
    });
    let is_right = status == Ok(i64::from(code) << 8);
    if !is_right {
        say(&format!("WRONG: a child of turn {turn}: {status:x?}"));
    }
    std::thread::sleep(Duration::from_millis(20));
    is_right
}

static ALARMS: AtomicU64 = AtomicU64::new(0);

extern "C" fn rings(_signal: i32) {
    ALARMS.fetch_add(1, SeqCst);
}

/// A program that a timer calls again and again.
pub fn alarmed() -> Result<u64, String> {
    child(|| {
        // Seconds and microseconds: each time, then the first one.
        let every = [0u64, 20_000, 0, 20_000];
        if handle(SIGALRM, rings).is_err() || call(SYS_SETITIMER, 0, every.as_ptr() as u64, 0) != 0 {
            return wrong("no timer");
        }
        let (mut seen, mut last) = (0, Instant::now());
        while !IS_OVER.load(SeqCst) {
            std::thread::sleep(Duration::from_millis(5));
            let now = ALARMS.load(SeqCst);
            if now != seen {
                (seen, last) = (now, Instant::now());
            } else if last.elapsed() > Duration::from_secs(8) {
                return wrong(&format!("the timer has rung {seen} times, then no more"));
            }
        }
        RIGHT
    })
}

static WAITED: AtomicU64 = AtomicU64::new(0);

extern "C" fn has_waited(_signal: i32) {
    WAITED.fetch_add(1, SeqCst);
}

fn block(how: u64) -> bool {
    let mask = 1u64 << (WAITS - 1);
    // SAFETY: the kernel reads one mask.
    unsafe { syscall4(SYS_RT_SIGPROCMASK, how, &raw const mask as u64, 0, 8) == 0 }
}

/// Signals that this thread does not want yet.
pub fn send_for_later() -> Result<(), String> {
    handle(WAITS, has_waited)?;
    let me = call(SYS_GETPID, 0, 0, 0) as u64;
    let are_sent = block(0) && (0..HOW_MANY).all(|_| call(SYS_KILL, me, WAITS, 0) == 0);
    are_sent.then_some(()).ok_or("signals for later".into())
}

/// They come all, and only now.
pub fn take_what_waited() -> Result<(), String> {
    let before = WAITED.load(SeqCst);
    if !block(1) {
        return Err("rt_sigprocmask, at the end".into());
    }
    call(SYS_GETPID, 0, 0, 0);
    let after = WAITED.load(SeqCst);
    if (before, after) == (0, HOW_MANY) { Ok(()) } else { Err(format!("signals that waited: {before} came before, then {after} of {HOW_MANY}")) }
}
