//! VAR-53: messages, sockets and events. A program that takes every box, writes to the dead, or waits for somebody who
//! never answers: the others still speak, and nothing stays behind.

use crate::cores::{call, child, wait, SIGKILL};
use crate::lives::run_parts;
use crate::raw::*;
use exo_abi::numbers::*;
use std::time::{Duration, Instant};

type Answer = Result<(), String>;
const SO_RCVTIMEO: u64 = 20;
const PERSON: u64 = 1000;

fn millis(n: u64) {
    std::thread::sleep(Duration::from_millis(n));
}

fn in_a_child(what: &str, work: impl FnOnce() -> i32) -> Answer {
    match wait(child(work)?) {
        0 => Ok(()),
        status => Err(format!("{what}: status {status:#x}")),
    }
}

fn free_kib() -> u64 {
    let mut info = [0u64; 16];
    call(SYS_SYSINFO, info.as_mut_ptr() as u64, 0, 0);
    info[5] >> 10
}

/// An abstract name, that is nowhere on the disk.
fn name(of: &str) -> ([u8; 110], u64) {
    let mut address = [0u8; 110];
    address[0] = AF_UNIX as u8;
    address[3..3 + of.len()].copy_from_slice(of.as_bytes());
    (address, 3 + of.len() as u64)
}

fn socket(kind: i32) -> u64 {
    call(SYS_SOCKET, AF_UNIX as u64, kind as u64, 0) as u64
}

fn bound(kind: i32, to: &str) -> u64 {
    let (address, length) = name(to);
    let socket = socket(kind);
    call(SYS_BIND, socket, address.as_ptr() as u64, length);
    socket
}

fn connect(socket: u64, to: &str) -> i64 {
    let (address, length) = name(to);
    call(SYS_CONNECT, socket, address.as_ptr() as u64, length)
}

/// What needs a server: a connection through `network_server`, and the terminal.
fn servers_answer() -> Answer {
    in_a_child("servers do not answer any more", || {
        let socket = call(SYS_SOCKET, AF_INET as u64, SOCK_DGRAM as u64, 0);
        if socket < 0 {
            println!("VAR-53: socket: {socket}");
            return 1;
        }
        let address: [u8; 16] = [2, 0, 0, 0, 127, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0];
        i32::from(call(SYS_BIND, socket as u64, address.as_ptr() as u64, 16) != 0) * 2
    })
}

/// Every box for messages of the machine, taken by somebody that nobody writes to.
fn every_box_of_the_machine() -> Answer {
    servers_answer()?;
    let greedy = child(|| {
        call(SYS_SETGID, PERSON, 0, 0);
        call(SYS_SETUID, PERSON, 0, 0);
        let me = call(SYS_GETPID, 0, 0, 0) as u64;
        let mut buffer = [0u8; 240];
        let mut taken = 0;
        for number in 1..400u64 {
            // SAFETY: the buffer is ours. A limit of 1 ms.
            let got = unsafe { syscall6(SYS_IPC_RECV, (me << 32) | number, buffer.as_mut_ptr() as u64, 240, u64::from(IPC_FLAG_TIMEOUT), 1, 0) };
            taken += i32::from(got == ETIMEDOUT as i64 || got == EAGAIN as i64);
        }
        println!("VAR-53: {taken} boxes");
        millis(8000);
        0
    })?;
    millis(2500);
    let answer = servers_answer();
    call(SYS_KILL, greedy, SIGKILL, 0);
    wait(greedy);
    answer?;
    servers_answer()
}

/// Letters to somebody who has left.
fn letters_to_the_dead() -> Answer {
    in_a_child("letters to a closed socket", || {
        let letter = vec![7u8; 60_000];
        let before = free_kib();
        let mut accepted = 0;
        for _ in 0..30 {
            let to = bound(SOCK_DGRAM, "var53-dead");
            let from = socket(SOCK_DGRAM | SOCK_NONBLOCK);
            if connect(from, "var53-dead") != 0 {
                return 1;
            }
            call(SYS_CLOSE, to, 0, 0);
            accepted += (0..64).filter(|_| call(SYS_WRITE, from, letter.as_ptr() as u64, letter.len() as u64) > 0).count();
            call(SYS_CLOSE, from, 0, 0);
        }
        millis(200);
        let lost = before.saturating_sub(free_kib());
        if accepted > 0 || lost > 16 << 10 {
            println!("VAR-53: {accepted} letters accepted for closed sockets, {lost} KiB lost");
            return 2;
        }
        0
    })
}

/// `accept` with an address that leads nowhere: whoever called is told that nobody is there.
fn a_visitor_nobody_lets_in() -> Answer {
    in_a_child("accept that fails", || {
        let host = bound(SOCK_STREAM, "var53-host");
        call(SYS_LISTEN, host, 8, 0);
        let visitor = socket(SOCK_STREAM);
        if connect(visitor, "var53-host") != 0 {
            return 1;
        }
        let mut address = [0u8; 110];
        let got = call(SYS_ACCEPT, host, address.as_mut_ptr() as u64, 8);
        if got >= 0 {
            return 0;
        }
        // Either the visitor is still at the door, or it knows that it was sent away.
        let mut length = 110u32;
        call(SYS_FCNTL, host, F_SETFL, O_NONBLOCK);
        if call(SYS_ACCEPT, host, address.as_mut_ptr() as u64, &raw mut length as u64) >= 0 {
            return 0;
        }
        call(SYS_FCNTL, visitor, F_SETFL, O_NONBLOCK);
        let mut byte = 0u8;
        i32::from(call(SYS_READ, visitor, &raw mut byte as u64, 1) != 0) * 2
    })
}

/// A letter arrives whatever the call it was sent with, and the call it is read with.
fn letters_by_any_call() -> Answer {
    #[repr(C)]
    struct Header {
        name: u64,
        name_length: u32,
        parts: u64,
        count: u64,
        control: u64,
        control_length: u64,
        flags: u32,
    }
    in_a_child("sendmsg and recvmsg on letters", || {
        for (i, (by_message, read_by_message)) in [(false, false), (false, true), (true, false), (true, true)].into_iter().enumerate() {
            let place = format!("var53-letters-{i}");
            let to = bound(SOCK_DGRAM | SOCK_NONBLOCK, &place);
            let from = socket(SOCK_DGRAM | SOCK_NONBLOCK);
            connect(from, &place);
            for text in [&b"first"[..], b"the second"] {
                let part = [text.as_ptr() as u64, text.len() as u64];
                let header = Header { name: 0, name_length: 0, parts: part.as_ptr() as u64, count: 1, control: 0, control_length: 0, flags: 0 };
                let sent = if by_message { call(SYS_SENDMSG, from, &raw const header as u64, 0) } else { call(SYS_WRITE, from, part[0], part[1]) };
                if sent != text.len() as i64 {
                    println!("VAR-53: letter {i} not sent: {sent}");
                    return 1;
                }
            }
            for text in [&b"first"[..], b"the second"] {
                let mut buffer = [0u8; 64];
                let part = [buffer.as_mut_ptr() as u64, 64];
                let mut header = Header { name: 0, name_length: 0, parts: part.as_ptr() as u64, count: 1, control: 0, control_length: 0, flags: 0 };
                let got = if read_by_message { call(SYS_RECVMSG, to, &raw mut header as u64, 0) } else { call(SYS_READ, to, part[0], part[1]) };
                if got != text.len() as i64 || &buffer[..text.len()] != text {
                    println!("VAR-53: sendmsg {by_message}, recvmsg {read_by_message}: {got} instead of {}", text.len());
                    return 2;
                }
            }
            call(SYS_CLOSE, to, 0, 0);
            call(SYS_CLOSE, from, 0, 0);
        }
        0
    })
}

/// Letters that nobody reads, from one user: the memory of the others stays theirs.
fn letters_nobody_reads() -> Answer {
    let before = free_kib();
    let writer = child(|| {
        call(SYS_SETGID, PERSON, 0, 0);
        call(SYS_SETUID, PERSON, 0, 0);
        let letter = vec![7u8; 60_000];
        for i in 0..300 {
            let place = format!("var53-heap-{i}");
            let to = bound(SOCK_DGRAM, &place);
            let from = socket(SOCK_DGRAM | SOCK_NONBLOCK);
            if (to as i64) < 0 || connect(from, &place) != 0 {
                break;
            }
            while call(SYS_WRITE, from, letter.as_ptr() as u64, letter.len() as u64) > 0 {}
        }
        // One letter that would be larger than the machine.
        let from = socket(SOCK_DGRAM | SOCK_NONBLOCK);
        connect(from, "var53-heap-0");
        // SAFETY: the kernel checks the length.
        unsafe { syscall6(SYS_SENDTO, from, letter.as_ptr() as u64, 1 << 40, 0, 0, 0) };
        println!("VAR-53: {} MiB of letters", before.saturating_sub(free_kib()) >> 10);
        i32::from(before.saturating_sub(free_kib()) > 128 << 10)
    })?;
    match wait(writer) {
        0 => Ok(()),
        status => Err(format!("one user keeps more than 128 MiB of letters in the kernel: {status:#x}")),
    }
}

/// `read` on an event that has not come waits for it.
fn an_event_that_comes_later() -> Answer {
    in_a_child("eventfd", || {
        let event = call(SYS_EVENTFD2, 0, 0, 0) as u64;
        let sender = child(|| {
            millis(200);
            i32::from(call(SYS_WRITE, event, &3u64 as *const _ as u64, 8) != 8)
        });
        let mut value = 0u64;
        let got = call(SYS_READ, event, &raw mut value as u64, 8);
        let _ = sender.map(wait);
        if got == 8 && value == 3 { 0 } else { 1 }
    })
}

/// A socket with a limit of time does not wait for ever.
fn a_patience_that_ends() -> Answer {
    let pid = child(|| {
        let mut ends = [0i32; 2];
        // SAFETY: the kernel writes two numbers.
        unsafe { syscall4(SYS_SOCKETPAIR, AF_UNIX as u64, SOCK_STREAM as u64, 0, ends.as_mut_ptr() as u64) };
        let patience = [0u64, 200_000];
        // SAFETY: the kernel copies the option.
        if unsafe { syscall5(SYS_SETSOCKOPT, ends[0] as u64, SOL_SOCKET as u64, SO_RCVTIMEO, patience.as_ptr() as u64, 16) } != 0 {
            return 0;
        }
        let mut byte = 0u8;
        let began = Instant::now();
        let got = call(SYS_READ, ends[0] as u64, &raw mut byte as u64, 1);
        i32::from(got != EAGAIN as i64 || began.elapsed() < Duration::from_millis(100))
    })?;
    let limit = Instant::now() + Duration::from_secs(5);
    loop {
        let mut status = 0i32;
        match call(SYS_WAIT4, pid, &raw mut status as u64, 1) {
            0 if Instant::now() < limit => millis(10),
            0 => {
                call(SYS_KILL, pid, SIGKILL, 0);
                wait(pid);
                return Err("SO_RCVTIMEO is accepted, and the read waits for ever".into());
            }
            _ if status == 0 => return Ok(()),
            _ => return Err(format!("SO_RCVTIMEO: status {status:#x}")),
        }
    }
}

/// Sockets that a full table refuses are not left in the server.
fn pairs_at_the_limit() -> Answer {
    in_a_child("pairs at the limit of descriptors", || {
        let limit = [32u64, 32];
        call(SYS_SETRLIMIT, 7, limit.as_ptr() as u64, 0);
        while call(SYS_OPEN, c"/dev/null".as_ptr() as u64, O_RDONLY, 0) >= 0 {}
        // Room for one.
        call(SYS_CLOSE, 20, 0, 0);
        let mut ends = [0i32; 2];
        for _ in 0..300 {
            // SAFETY: the kernel writes two numbers.
            if unsafe { syscall4(SYS_SOCKETPAIR, AF_INET as u64, SOCK_STREAM as u64, 0, ends.as_mut_ptr() as u64) } == 0 {
                return 1;
            }
        }
        0
    })?;
    servers_answer()
}

/// Many questions to a server of names that does not answer: the others still speak.
fn questions_without_an_answer() -> Answer {
    let asker = child(|| {
        for i in 0..90 {
            let _ = std::thread::Builder::new().stack_size(64 << 10).spawn(move || {
                let _ = std::net::ToSocketAddrs::to_socket_addrs(&(format!("n{i}.nowhere.invalid"), 80));
            });
        }
        millis(6000);
        0
    })?;
    millis(1000);
    let answers: Vec<_> = (0..5).map(|_| servers_answer()).collect();
    call(SYS_KILL, asker, SIGKILL, 0);
    wait(asker);
    answers.into_iter().collect()
}

const PARTS: &[(&str, fn() -> Answer)] = &[
    ("boxes", every_box_of_the_machine),
    ("dead", letters_to_the_dead),
    ("visitor", a_visitor_nobody_lets_in),
    ("letters", letters_by_any_call),
    ("unread", letters_nobody_reads),
    ("event", an_event_that_comes_later),
    ("patience", a_patience_that_ends),
    ("pairs", pairs_at_the_limit),
    ("questions", questions_without_an_answer),
];

pub fn run() -> Answer {
    run_parts(PARTS, "var53-parts")
}
