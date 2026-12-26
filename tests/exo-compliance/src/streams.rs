//! Pipes and local sockets: bytes that go from one program to another, and nobody else in between.

use crate::cores::{call, child, wait};
use crate::raw::*;
use exo_abi::numbers::*;
use std::time::{Duration, Instant};

const EAGAIN: i64 = -11;
/// `mmap` of what cannot be read, as the writing end of a pipe.
const EACCES: i64 = -13;
const EINVAL: i64 = -22;
const ENODEV: i64 = -19;
const ESPIPE: i64 = -29;
const O_NONBLOCK: u64 = 0o4000;
const SOCK_STREAM: u64 = 1;
const SIZE: usize = 32;

/// Two numbers of files, closed at the end.
struct Pair([i32; 2]);

impl Pair {
    fn new(number: u64, flags: u64) -> Result<Self, String> {
        let mut ends = [-1i32; 2];
        let at = ends.as_mut_ptr() as u64;
        // SAFETY: both calls write two numbers in `ends`.
        let result = unsafe {
            match number {
                SYS_SOCKETPAIR => syscall4(SYS_SOCKETPAIR, 1, SOCK_STREAM | flags, 0, at),
                _ => syscall2(SYS_PIPE2, at, flags),
            }
        };
        if result == 0 { Ok(Self(ends)) } else { Err(format!("a new pair: {result}")) }
    }

    fn sockets() -> Result<Self, String> {
        Self::new(SYS_SOCKETPAIR, O_NONBLOCK)
    }

    fn pipe(flags: u64) -> Result<Self, String> {
        Self::new(SYS_PIPE2, flags)
    }

    fn end(&self, i: usize) -> u64 {
        self.0[i] as u64
    }

    fn write(&self, i: usize, bytes: &[u8]) -> i64 {
        call(SYS_WRITE, self.end(i), bytes.as_ptr() as u64, bytes.len() as u64)
    }

    fn read(&self, i: usize, bytes: &mut [u8]) -> i64 {
        call(SYS_READ, self.end(i), bytes.as_mut_ptr() as u64, bytes.len() as u64)
    }
}

impl Drop for Pair {
    fn drop(&mut self) {
        self.0.iter().for_each(|&end| drop(call(SYS_CLOSE, end as u64, 0, 0)));
    }
}

fn at(number: u64, fd: u64, bytes: &mut [u8], place: u64) -> i64 {
    // SAFETY: the kernel reads or writes `bytes`, no more.
    unsafe { syscall4(number, fd, bytes.as_mut_ptr() as u64, bytes.len() as u64, place) }
}

/// A file in memory with this content, to feed the calls that copy from a file.
fn file_with(content: &[u8]) -> Result<u64, String> {
    let fd = call(SYS_MEMFD_CREATE, c"streams".as_ptr() as u64, 0, 0);
    if fd < 0 || call(SYS_WRITE, fd as u64, content.as_ptr() as u64, content.len() as u64) != content.len() as i64 {
        return Err(format!("memfd: {fd}"));
    }
    call(SYS_LSEEK, fd as u64, 0, 0);
    Ok(fd as u64)
}

/// Every way to write `content` at the start of `fd` as if it were a file. Gives what each one answers.
fn write_as_a_file(fd: u64, content: &[u8]) -> Result<[(&'static str, i64); 5], String> {
    let source = file_with(content)?;
    let mut copy = content.to_vec();
    let size = content.len() as u64;
    let pwrite = at(SYS_PWRITE64, fd, &mut copy, 0);
    // SAFETY: numbers only.
    let (sendfile, copied) = unsafe {
        let sendfile = syscall4(SYS_SENDFILE, fd, source, 0, size);
        call(SYS_LSEEK, source, 0, 0);
        (sendfile, syscall6(SYS_COPY_FILE_RANGE, source, 0, fd, 0, size, 0))
    };
    // SAFETY: a new mapping, that only these lines use.
    let mapped = unsafe {
        let page = syscall6(SYS_MMAP, 0, 4096, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
        if page > 0 {
            std::ptr::copy_nonoverlapping(content.as_ptr(), page as *mut u8, content.len());
            syscall2(SYS_MUNMAP, page as u64, 4096);
        }
        page
    };
    // SAFETY: numbers only.
    let grown = unsafe { syscall4(SYS_FALLOCATE, fd, 0, 0, 4096) };
    call(SYS_CLOSE, source, 0, 0);
    Ok([("pwrite", pwrite), ("sendfile", sendfile), ("copy_file_range", copied), ("mmap", mapped), ("fallocate", grown)])
}

/// A stream is not a file: there is no place to read or write at.
fn no_places() -> Result<(), String> {
    for pair in [Pair::sockets()?, Pair::pipe(O_NONBLOCK)?] {
        let (from, to) = (0, 1);
        if pair.write(to, b"before") != 6 {
            return Err("write".into());
        }
        let mut seen = [0u8; SIZE];
        let read = at(SYS_PREAD64, pair.end(from), &mut seen, 0);
        if read != ESPIPE || seen != [0; SIZE] {
            return Err(format!("pread: {read}, {seen:x?}"));
        }
        for (how, answer) in write_as_a_file(pair.end(to), &[0xEE; SIZE])? {
            if ![ESPIPE, EINVAL, ENODEV].contains(&answer) && (how, answer) != ("mmap", EACCES) {
                return Err(format!("{how} in a stream: {answer}"));
            }
        }
        let mut got = [0u8; 64];
        let size = pair.read(from, &mut got);
        if size != 6 || &got[..6] != b"before" {
            return Err(format!("the stream has changed: {size}, {:x?}", &got[..size.max(0) as usize]));
        }
    }
    Ok(())
}

/// The kernel names each socket: a letter, "EXO", and a number that grows.
fn name_of_socket(number: u64) -> [u8; SIZE] {
    let mut name = [0u8; SIZE];
    name[..4].copy_from_slice(b"\x5CEXO");
    name[4..12].copy_from_slice(&number.to_le_bytes());
    name
}

/// Another program tries to put itself at the end of a conversation that is not its own.
fn stranger(first: u64) -> i32 {
    let Ok(mine) = Pair::sockets() else { return 2 };
    let mut name = [0u8; SIZE];
    let known = at(SYS_PREAD64, mine.end(0), &mut name, 0) == SIZE as i64;
    let around = if known { u64::from_le_bytes(name[4..12].try_into().unwrap_or_default()) } else { first };
    for number in around.saturating_sub(24)..around {
        if write_as_a_file(mine.end(0), &name_of_socket(number)).is_err() {
            return 3;
        }
        mine.write(0, b"it is me, your friend");
    }
    0
}

fn nobody_in_between() -> Result<(), String> {
    let friends = Pair::sockets()?;
    let pid = child(|| {
        // It has nothing from its parent.
        friends.0.iter().for_each(|&end| drop(call(SYS_CLOSE, end as u64, 0, 0)));
        stranger(200)
    })?;
    let status = wait(pid);
    let mut heard = [0u8; 64];
    for end in 0..2 {
        let size = friends.read(end, &mut heard);
        if size != EAGAIN {
            return Err(format!("a stranger speaks in a private socket: {:?}", String::from_utf8_lossy(&heard[..size.max(0) as usize])));
        }
    }
    if status == 0 { Ok(()) } else { Err(format!("the stranger: status {status:#x}")) }
}

/// The byte number `i` of a long message: a byte lost, repeated or moved is seen.
fn byte(i: u64) -> u8 {
    (i.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 56) as u8
}

/// Megabytes in pieces of every size, small and larger than what a stream holds.
fn long_message(pair: Pair, writer: usize, reader: usize) -> Result<(), String> {
    const TOTAL: u64 = 6 << 20;
    let pid = child(|| {
        let (mut sent, mut random) = (0u64, 0x1234_5678_9ABC_DEF1u64);
        while sent < TOTAL {
            random = random.wrapping_mul(0xD1B5_4A32_D192_ED03).rotate_left(23);
            let most = [16, 700, 5000, 200_000][(random >> 60) as usize & 3];
            let size = (1 + (random >> 8) % most).min(TOTAL - sent);
            let piece: Vec<u8> = (sent..sent + size).map(byte).collect();
            let mut done = 0;
            while done < piece.len() {
                match pair.write(writer, &piece[done..]) {
                    n if n > 0 => done += n as usize,
                    EAGAIN => std::thread::yield_now(),
                    _ => return 4,
                }
            }
            sent += size;
        }
        0
    })?;
    let (mut got, mut buffer) = (0u64, vec![0u8; 150_000]);
    let mut size = 1;
    while got < TOTAL {
        size = (size * 7 + 3) % buffer.len();
        match pair.read(reader, &mut buffer[..size + 1]) {
            n if n > 0 => {
                if let Some(i) = (0..n as usize).find(|&i| buffer[i] != byte(got + i as u64)) {
                    call(SYS_KILL, pid, 9, 0);
                    return Err(format!("byte {} is wrong", got + i as u64));
                }
                got += n as u64;
            }
            EAGAIN => std::thread::yield_now(),
            other => return Err(format!("read after {got} bytes: {other}")),
        }
    }
    let status = wait(pid);
    if status != 0 || pair.read(reader, &mut [0]) != EAGAIN {
        return Err(format!("the writer: status {status:#x}, or bytes too many"));
    }
    Ok(())
}

/// Eight programs write lines of 100 to 4,000 bytes in the same pipe: each line arrives in one piece.
fn whole_lines() -> Result<(), String> {
    const LINES: usize = 60;
    let pipe = Pair::pipe(0)?;
    let mut writers = Vec::new();
    for who in 0..8u8 {
        writers.push(child(|| {
            for line in 0..LINES {
                let size = 100 + (line * 977 + who as usize * 131) % 3900;
                let mut bytes = vec![b'a' + who; size];
                bytes[..2].copy_from_slice(&(size as u16).to_le_bytes());
                if pipe.write(1, &bytes) != size as i64 {
                    return 5;
                }
            }
            0
        })?);
    }
    call(SYS_CLOSE, pipe.end(1), 0, 0);
    let (mut all, mut block) = (Vec::new(), vec![0u8; 3000]);
    loop {
        match pipe.read(0, &mut block) {
            0 => break,
            n if n > 0 => all.extend_from_slice(&block[..n as usize]),
            other => return Err(format!("read: {other}")),
        }
    }
    let (mut rest, mut lines) = (&all[..], 0);
    while let [a, b, letter, ..] = *rest {
        let size = u16::from_le_bytes([a, b]) as usize;
        if size > rest.len() || rest[2..size].iter().any(|&c| c != letter) {
            return Err(format!("line {lines} is cut or mixed with another one"));
        }
        rest = &rest[size..];
        lines += 1;
    }
    let statuses: Vec<i64> = writers.into_iter().map(wait).collect();
    if lines != 8 * LINES || !rest.is_empty() || statuses.iter().any(|&status| status != 0) {
        return Err(format!("{lines} lines of {}, writers {statuses:?}", 8 * LINES));
    }
    Ok(())
}

/// From one pipe to a smaller room in another: what does not fit stays in the first.
fn nothing_is_lost_on_the_way() -> Result<(), String> {
    let (from, to) = (Pair::pipe(O_NONBLOCK)?, Pair::pipe(O_NONBLOCK)?);
    let message: Vec<u8> = (0..60_000).map(byte).collect();
    let before = vec![0u8; 40_000];
    if from.write(1, &message) != 60_000 || to.write(1, &before) != 40_000 {
        return Err("write".into());
    }
    let (mut got, mut block, mut moved) = (Vec::new(), vec![0u8; 9000], 0);
    let mut skip = before.len();
    for _ in 0..1000 {
        // SAFETY: numbers only.
        let size = unsafe { syscall6(SYS_SPLICE, from.end(0), 0, to.end(1), 0, 60_000, 0) };
        moved += size.max(0) as usize;
        let n = to.read(0, &mut block).max(0) as usize;
        let old = skip.min(n);
        skip -= old;
        got.extend_from_slice(&block[old..n]);
        if got.len() == message.len() {
            break;
        }
    }
    if got != message || moved != message.len() {
        return Err(format!("splice: {} bytes moved, {} of {} arrived", moved, got.len(), message.len()));
    }
    Ok(())
}

/// A program looks at the kind of a file before it chooses how to read it.
fn each_kind_is_known() -> Result<(), String> {
    const KIND: u32 = 0o170_000;
    for (pair, expected) in [(Pair::sockets()?, 0o140_000), (Pair::pipe(0)?, 0o010_000)] {
        let mut stat = [0u32; 64];
        let result = call(SYS_FSTAT, pair.end(0), stat.as_mut_ptr() as u64, 0);
        if result != 0 || stat[6] & KIND != expected {
            return Err(format!("fstat: {result}, mode {:o}, expected {expected:o}", stat[6]));
        }
    }
    Ok(())
}

/// A child sleeps in `sleep`, then `wake` happens: the child must end soon. The kernel looks again after one second
/// anyway: longer than `SOON` means that nobody has told it.
fn wakes(what: &str, expected: i64, sleep: impl FnOnce() -> i32, wake: impl FnOnce()) -> Result<(), String> {
    const SOON: Duration = Duration::from_millis(700);
    let pid = child(sleep)?;
    std::thread::sleep(Duration::from_millis(150));
    let began = Instant::now();
    wake();
    let status = wait(pid);
    let time = began.elapsed();
    if status & 0x7F != expected || (expected == 0 && status != 0) || time > SOON {
        return Err(format!("{what}: status {status:#x} after {time:?}"));
    }
    Ok(())
}

fn sleepers_are_told() -> Result<(), String> {
    const SIGPIPE: i64 = 13;
    let close = |fd: u64| drop(call(SYS_CLOSE, fd, 0, 0));
    let full = |pair: &Pair, end: usize| while pair.write(end, &[1; 4096]) == 4096 {};
    let (block, none) = (0, &mut [0u8; 8]);
    let blocking = |pair: &Pair| pair.0.iter().for_each(|&fd| drop(call(SYS_FCNTL, fd as u64, 4, 0)));

    let pipe = Pair::pipe(block)?;
    wakes("a byte in a pipe", 0, || (pipe.read(0, none) != 1) as i32, || drop(pipe.write(1, b"x")))?;
    let pipe = Pair::pipe(block)?;
    wakes("the last writer leaves", 0, || { close(pipe.end(1)); (pipe.read(0, none) != 0) as i32 }, || close(pipe.end(1)))?;
    let pipe = Pair::pipe(O_NONBLOCK)?;
    full(&pipe, 1);
    blocking(&pipe);
    wakes("room in a pipe", 0, || (pipe.write(1, b"x") != 1) as i32, || drop(pipe.read(0, &mut [0; 9000])))?;
    let pipe = Pair::pipe(O_NONBLOCK)?;
    full(&pipe, 1);
    blocking(&pipe);
    wakes("the last reader leaves", SIGPIPE, || { close(pipe.end(0)); pipe.write(1, b"x"); 1 }, || close(pipe.end(0)))?;

    let pair = Pair::new(SYS_SOCKETPAIR, block)?;
    wakes("a byte in a socket", 0, || (pair.read(0, none) != 1) as i32, || drop(pair.write(1, b"x")))?;
    let pair = Pair::new(SYS_SOCKETPAIR, block)?;
    wakes("the other end leaves", 0, || { close(pair.end(1)); (pair.read(0, none) != 0) as i32 }, || close(pair.end(1)))?;
    let pair = Pair::new(SYS_SOCKETPAIR, block)?;
    wakes("the other end says no more", 0, || (pair.read(0, none) != 0) as i32, || drop(call(SYS_SHUTDOWN, pair.end(1), 1, 0)))?;
    let pair = Pair::sockets()?;
    full(&pair, 0);
    blocking(&pair);
    wakes("room in a socket", 0, || (pair.write(0, b"x") != 1) as i32, || drop(pair.read(1, &mut [0; 9000])))?;
    let pair = Pair::sockets()?;
    full(&pair, 0);
    blocking(&pair);
    wakes("nobody reads any more", SIGPIPE, || { close(pair.end(1)); pair.write(0, b"x"); 1 }, || close(pair.end(1)))?;

    // Eight programs sleep, each on its own socket: only the right one answers, and at once.
    let pairs: Vec<Pair> = (0..8).map(|_| Pair::new(SYS_SOCKETPAIR, block)).collect::<Result<_, _>>()?;
    let mut echoes = Vec::new();
    for pair in &pairs {
        echoes.push(child(|| {
            let mut byte = [0u8];
            while pair.read(1, &mut byte) == 1 && byte[0] != 0 {
                pair.write(1, &[byte[0] ^ 0xFF]);
            }
            0
        })?);
    }
    let (mut random, mut longest, mut answer) = (0x9E37_79B9_7F4A_7C15u64, Duration::ZERO, [0u8]);
    for _ in 0..400 {
        random = random.wrapping_mul(0xD1B5_4A32_D192_ED03).rotate_left(23);
        let (pair, byte) = (&pairs[random as usize >> 40 & 7], 1 + (random >> 50) as u8 % 200);
        let began = Instant::now();
        if pair.write(0, &[byte]) != 1 || pair.read(0, &mut answer) != 1 || answer[0] != byte ^ 0xFF {
            return Err("a wrong answer among eight programs".into());
        }
        longest = longest.max(began.elapsed());
    }
    pairs.iter().for_each(|pair| drop(pair.write(0, &[0])));
    echoes.into_iter().for_each(|pid| drop(wait(pid)));
    if longest > Duration::from_millis(700) {
        return Err(format!("one of eight programs has slept {longest:?}"));
    }
    Ok(())
}

pub fn run() -> Result<(), String> {
    nobody_in_between()?;
    sleepers_are_told()?;
    each_kind_is_known()?;
    nothing_is_lost_on_the_way()?;
    no_places()?;
    long_message(Pair::pipe(O_NONBLOCK)?, 1, 0).map_err(|why| format!("pipe: {why}"))?;
    long_message(Pair::sockets()?, 0, 1).map_err(|why| format!("socket: {why}"))?;
    whole_lines()
}
