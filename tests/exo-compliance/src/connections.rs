//! Programs that end while they hold connections. What they have written arrives, the other side knows
//! how it ended, and the machine goes on: it used to stop for good when a signal killed such a program.

use crate::cores::{call, child, SIGKILL};
use crate::raw::syscall4;
use exo_abi::numbers::*;
use std::io::{ErrorKind, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::time::Duration;

const SIGPIPE: i64 = 13;
const SIGSEGV: i64 = 11;
/// More than one segment, less than the buffers.
const SIZE: usize = 100_000;
const LIMIT: Option<Duration> = Some(Duration::from_secs(20));

fn text(error: std::io::Error) -> String {
    format!("{error} ({:?})", error.raw_os_error())
}

fn payload() -> Vec<u8> {
    (0..SIZE).map(|i| (i * 31 % 251) as u8).collect()
}

/// Status of a child, without the bit that says that a dump of its memory was made.
fn wait(pid: u64) -> i64 {
    match crate::cores::wait(pid) {
        status if status < 0 => status,
        status => status & !0x80,
    }
}

/// A child does `work` with its end of a connection. Gives its PID and the other end.
fn connected(listener: &TcpListener, work: impl FnOnce(TcpStream) -> i32) -> Result<(u64, TcpStream), String> {
    let address = listener.local_addr().map_err(text)?;
    let pid = child(|| TcpStream::connect(address).map_or(99, work))?;
    let (stream, _) = listener.accept().map_err(text)?;
    stream.set_read_timeout(LIMIT).map_err(text)?;
    Ok((pid, stream))
}

fn stay(_stream: TcpStream) -> i32 {
    std::thread::sleep(Duration::from_secs(60));
    98
}

/// Writes, then ends in the way of `end`, with the connection open.
fn all_arrives(listener: &TcpListener, name: &str, status: i64, end: fn(TcpStream) -> i32) -> Result<(), String> {
    let (pid, mut stream) = connected(listener, |mut stream| match stream.write_all(&payload()) {
        Ok(()) => end(stream),
        Err(_) => 97,
    })?;
    let mut first = [0u8; 1];
    stream.read_exact(&mut first).map_err(text)?;
    if status == SIGKILL as i64 {
        std::thread::sleep(Duration::from_millis(50));
        call(SYS_KILL, pid, SIGKILL, 0);
    }
    let ended = wait(pid);
    // Nobody reads for a while: the end must not be thrown away meanwhile.
    std::thread::sleep(Duration::from_millis(200));
    let mut rest = Vec::new();
    stream.read_to_end(&mut rest).map_err(|error| format!("{name}: {}", text(error)))?;
    rest.insert(0, first[0]);
    if ended != status || rest != payload() {
        return Err(format!("{name}: status {ended:#x}, {} bytes of {SIZE}", rest.len()));
    }
    Ok(())
}

/// The child dies with bytes that it has not read: the other side must not believe that they were.
fn unread_bytes_are_an_error(listener: &TcpListener) -> Result<(), String> {
    let (pid, mut stream) = connected(listener, stay)?;
    stream.write_all(b"never read").map_err(text)?;
    std::thread::sleep(Duration::from_millis(50));
    call(SYS_KILL, pid, SIGKILL, 0);
    let ended = wait(pid);
    match stream.read(&mut [0; 16]) {
        Err(error) if error.kind() == ErrorKind::ConnectionReset && ended == SIGKILL as i64 => Ok(()),
        other => Err(format!("unread bytes: status {ended:#x}, then {other:?}")),
    }
}

/// Killed while it waits for bytes that never come.
fn killed_while_it_reads(listener: &TcpListener) -> Result<(), String> {
    let (pid, mut stream) = connected(listener, |mut stream| {
        let _ = stream.read(&mut [0; 16]);
        96
    })?;
    std::thread::sleep(Duration::from_millis(50));
    call(SYS_KILL, pid, SIGKILL, 0);
    match (wait(pid), stream.read(&mut [0; 16])) {
        (9, Ok(0)) => Ok(()),
        other => Err(format!("killed in a read: {other:?}")),
    }
}

/// `SIGPIPE` kills those who write to nobody, unless they ignore it. Never goes to a new connection.
fn writing_to_nobody(listener: &TcpListener) -> Result<(), String> {
    for ignored in [false, true] {
        let (pid, stream) = connected(listener, |mut stream| {
            let handler: [u64; 4] = [u64::from(ignored), 0, 0, 0];
            // SAFETY: `handler` is a `struct sigaction` of the kernel.
            unsafe { syscall4(SYS_RT_SIGACTION, SIGPIPE as u64, handler.as_ptr() as u64, 0, 8) };
            for _ in 0..200 {
                if let Err(error) = stream.write_all(&payload()) {
                    return i32::from(!matches!(error.kind(), ErrorKind::BrokenPipe | ErrorKind::ConnectionReset));
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            95
        })?;
        stream.shutdown(Shutdown::Write).map_err(text)?;
        drop(stream);
        let ended = wait(pid);
        if ended != if ignored { 0 } else { SIGPIPE } {
            return Err(format!("writes to nobody, ignored={ignored}: status {ended:#x}"));
        }
    }
    listener.set_nonblocking(true).map_err(text)?;
    let other = listener.accept();
    listener.set_nonblocking(false).map_err(text)?;
    match other {
        Err(error) if error.kind() == ErrorKind::WouldBlock => Ok(()),
        other => Err(format!("a connection that nobody asked for: {other:?}")),
    }
}

/// More connections, one after the other, than there are places for: the closed ones give theirs back.
fn many_in_a_row(listener: &TcpListener) -> Result<(), String> {
    let address = listener.local_addr().map_err(text)?;
    for i in 0..300u32 {
        let mut client = TcpStream::connect(address).map_err(|e| format!("connection {i}: {}", text(e)))?;
        let (mut server, _) = listener.accept().map_err(|e| format!("accept {i}: {}", text(e)))?;
        client.write_all(&i.to_le_bytes()).map_err(|e| format!("write {i}: {}", text(e)))?;
        drop(client);
        let mut got = Vec::new();
        server.read_to_end(&mut got).map_err(|e| format!("read {i}: {}", text(e)))?;
        if got != i.to_le_bytes() {
            return Err(format!("connection {i}: {got:?}"));
        }
    }
    Ok(())
}

pub fn run() -> Result<(), String> {
    let listener = TcpListener::bind("127.0.0.1:0").map_err(text)?;
    all_arrives(&listener, "exits with a connection", 0, |stream| {
        std::mem::forget(stream);
        0
    })?;
    all_arrives(&listener, "closes and exits", 0, |stream| {
        drop(stream);
        0
    })?;
    all_arrives(&listener, "killed with a connection", SIGKILL as i64, stay)?;
    all_arrives(&listener, "memory fault with a connection", SIGSEGV, |stream| {
        std::mem::forget(stream);
        // SAFETY: none: this program must be killed here.
        unsafe { (8 as *mut u64).write_volatile(1) };
        94
    })?;
    unread_bytes_are_an_error(&listener)?;
    killed_while_it_reads(&listener)?;
    writing_to_nobody(&listener)?;
    many_in_a_row(&listener)
}
