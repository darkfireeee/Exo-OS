//! How long a program waits for another one.

use crate::cores::{call, child, processor, wait};
use exo_abi::numbers::*;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream, UdpSocket};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

/// Times of the same action, the shortest first.
struct Times(Vec<Duration>);

impl Times {
    fn of(count: usize, mut action: impl FnMut() -> Result<(), String>) -> Result<Self, String> {
        let mut times = Vec::with_capacity(count);
        for _ in 0..count {
            let began = Instant::now();
            action()?;
            times.push(began.elapsed());
        }
        times.sort_unstable();
        Ok(Self(times))
    }

    /// `at(50)`: half of them are shorter.
    fn at(&self, percent: usize) -> Duration {
        self.0[(self.0.len() - 1) * percent / 100]
    }

    fn show(&self, name: &str) {
        let [half, many, most, all] = [50, 90, 95, 100].map(|percent| self.at(percent).as_nanos() as f64 / 1000.0);
        println!("ipc: {name}: {half:.1} us, 90 % under {many:.1}, 95 % under {most:.1}, longest {all:.1}");
    }
}

/// A byte goes to another program and comes back.
fn ping_pong(count: usize) -> Result<(Times, bool), String> {
    let io = |e: std::io::Error| e.to_string();
    let (mut mine, mut its) = UnixStream::pair().map_err(io)?;
    let pid = child(|| {
        let mut byte = [0u8];
        its.write_all(&(processor() as u8).to_le_bytes()).ok();
        while its.read_exact(&mut byte).is_ok() && byte[0] != 0 {
            its.write_all(&byte).ok();
        }
        0
    })?;
    let mut byte = [0u8];
    mine.read_exact(&mut byte).map_err(io)?;
    let apart = u32::from(byte[0]) != processor();
    let times = Times::of(count, || {
        mine.write_all(&[7]).map_err(io)?;
        mine.read_exact(&mut byte).map_err(io)
    });
    mine.write_all(&[0]).map_err(io)?;
    wait(pid);
    Ok((times?, apart))
}

/// `size` bytes from one thread to another by the network server, written `piece` by `piece`, in MiB per second.
fn loopback(size: usize, piece: usize) -> Result<f64, String> {
    let io = |e: std::io::Error| e.to_string();
    let listener = TcpListener::bind("127.0.0.1:0").map_err(io)?;
    let address = listener.local_addr().map_err(io)?;
    let sender = std::thread::spawn(move || -> std::io::Result<()> {
        let (mut to, piece) = (TcpStream::connect(address)?, vec![0x5A; piece]);
        (0..size / piece.len()).try_for_each(|_| to.write_all(&piece))
    });
    let (mut from, _) = listener.accept().map_err(io)?;
    let began = Instant::now();
    let (mut got, mut block) = (0, vec![0u8; 64 << 10]);
    while got < size {
        match from.read(&mut block).map_err(io)? {
            0 => return Err(format!("{got} bytes of {size}")),
            n => got += n,
        }
    }
    let seconds = began.elapsed().as_secs_f64();
    sender.join().map_err(|_| "the sender crashed")?.map_err(io)?;
    Ok(size as f64 / seconds / (1 << 20) as f64)
}

/// A program sends its question in two parts, and the other one answers: a part that waits for the acknowledgement of
/// the first one waits for a clock.
fn in_two_parts(count: usize) -> Result<Times, String> {
    let io = |e: std::io::Error| e.to_string();
    let listener = TcpListener::bind("127.0.0.1:0").map_err(io)?;
    let address = listener.local_addr().map_err(io)?;
    let asker = std::thread::spawn(move || -> Result<Times, String> {
        let mut to = TcpStream::connect(address).map_err(io)?;
        Times::of(count, || {
            to.write_all(b"GET /").and_then(|()| to.write_all(b"file")).map_err(io)?;
            to.read_exact(&mut [0; 2]).map_err(io)
        })
    });
    let (mut from, _) = listener.accept().map_err(io)?;
    while from.read_exact(&mut [0; 9]).is_ok() {
        from.write_all(b"OK").map_err(io)?;
    }
    asker.join().map_err(|_| "the asker crashed")?
}

/// Time that `sleeper` needs to see what `event` does, 20 ms after it began to wait. If nobody told the kernel, it would
/// look again after 100 ms only.
fn wakes(name: &str, sleeper: impl FnOnce() -> bool + Send, event: impl FnOnce() -> bool) -> Result<(), String> {
    let (seen, at) = std::thread::scope(|scope| {
        let sleeper = scope.spawn(move || (sleeper(), Instant::now()));
        std::thread::sleep(Duration::from_millis(20));
        let at = Instant::now();
        let happened = event();
        let (woken, end) = sleeper.join().map_err(|_| format!("{name}: crashed"))?;
        if !happened || !woken {
            return Err(format!("{name}: event {happened}, seen {woken}"));
        }
        Ok((end, at))
    })?;
    println!("ipc: wake, {name}: {} us", seen.saturating_duration_since(at).as_micros());
    Ok(())
}

/// Every way to wait for the network, each with what ends it.
fn every_wait() -> Result<(), String> {
    let io = |e: std::io::Error| e.to_string();
    let listener = TcpListener::bind("127.0.0.1:0").map_err(io)?;
    let address = listener.local_addr().map_err(io)?;
    let pair = || -> Result<(TcpStream, TcpStream), String> {
        let one = TcpStream::connect(address).map_err(io)?;
        Ok((one, listener.accept().map_err(io)?.0))
    };
    wakes("a connection for accept", || listener.accept().is_ok(), || TcpStream::connect(address).is_ok())?;
    let (mut a, mut b) = pair()?;
    wakes("bytes for a read", || b.read_exact(&mut [0; 3]).is_ok(), || a.write_all(b"abc").is_ok())?;
    let wait = |fd: i32, events: i16| {
        let mut entry = [fd as u32 as u64 | (events as u64) << 32];
        call(SYS_POLL, entry.as_mut_ptr() as u64, 1, u64::MAX) == 1
    };
    let fd = b.as_raw_fd();
    wakes("bytes for poll", || wait(fd, 1), || a.write_all(b"abc").is_ok())?;
    // The first bytes are still there: only more of them wakes this one (`EPOLLET`).
    let epoll = call(SYS_EPOLL_CREATE1, 0, 0, 0);
    let mut event = [0u32; 3];
    event[0] = 1 | 1 << 31;
    // SAFETY: the kernel reads an event of 12 bytes.
    let added = unsafe { crate::raw::syscall4(SYS_EPOLL_CTL, epoll as u64, 1, fd as u64, event.as_ptr() as u64) };
    let next = |timeout: u64| {
        let mut events = [0u32; 3];
        // SAFETY: the kernel writes one event of 12 bytes at most.
        unsafe { crate::raw::syscall4(SYS_EPOLL_WAIT, epoll as u64, events.as_mut_ptr() as u64, 1, timeout) }
    };
    if epoll < 0 || added != 0 || next(1000) != 1 {
        return Err(format!("epoll: {epoll}, {added}"));
    }
    wakes("more bytes for epoll", || next(u64::MAX) == 1, || a.write_all(b"def").is_ok())?;
    call(SYS_CLOSE, epoll as u64, 0, 0);
    // Two of them wait for the same socket, for different things.
    b.read_exact(&mut [0; 6]).map_err(io)?;
    let mut second = b.try_clone().map_err(io)?;
    wakes(
        "two readers",
        || std::thread::scope(|scope| {
            let other = scope.spawn(|| second.read(&mut [0; 1]).is_ok());
            b.read(&mut [0; 1]).is_ok() && other.join().unwrap_or(false)
        }),
        || a.write_all(b"xy").is_ok(),
    )?;
    // The queue is full until the other side reads.
    let block = vec![1u8; 64 << 10];
    a.set_nonblocking(true).map_err(io)?;
    let (mut written, mut quiet) = (0, 0);
    // Full for good, once what is on the way has arrived.
    while quiet < 3 {
        match a.write(&block) {
            Ok(size) => (written, quiet) = (written + size, 0),
            Err(_) => quiet += 1,
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    a.set_nonblocking(false).map_err(io)?;
    wakes("room for a write", || a.write_all(b"end").is_ok(), || b.read_exact(&mut vec![0; written]).is_ok())?;
    b.read_exact(&mut [0; 3]).map_err(io)?;
    wakes("the end for a read", || matches!(b.read(&mut [0; 9]), Ok(0)), || a.shutdown(std::net::Shutdown::Write).is_ok())?;
    let (one, two) = (UdpSocket::bind("127.0.0.1:0").map_err(io)?, UdpSocket::bind("127.0.0.1:0").map_err(io)?);
    let to = one.local_addr().map_err(io)?;
    wakes("a datagram", || one.recv(&mut [0; 9]).is_ok(), || two.send_to(b"hello", to).is_ok())
}

/// Each of these programs asks the server something, which may bring it to their processor, and then keeps this
/// processor busy for a while. Another one also needs the server.
fn question_among_the_selfish(count: usize) -> Result<Times, String> {
    const SELFISH: usize = 9;
    let selfish = || {
        let Ok(socket) = UdpSocket::bind("127.0.0.1:0") else { return 1 };
        loop {
            drop(socket.local_addr());
            let began = Instant::now();
            while began.elapsed() < Duration::from_millis(15) {
                std::hint::spin_loop();
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    let pids = (0..SELFISH).map(|_| child(selfish)).collect::<Result<Vec<_>, _>>()?;
    std::thread::sleep(Duration::from_millis(100));
    let socket = UdpSocket::bind("127.0.0.1:0").map_err(|e| e.to_string())?;
    let ask = || {
        let mut times = Vec::with_capacity(count);
        for _ in 0..count {
            // Some have asked since the last one.
            std::thread::sleep(Duration::from_millis(3));
            let began = Instant::now();
            socket.local_addr().map_err(|e| e.to_string())?;
            times.push(began.elapsed());
        }
        times.sort_unstable();
        Ok(Times(times))
    };
    let times = ask();
    for pid in pids {
        call(SYS_KILL, pid, 9, 0);
        wait(pid);
    }
    times
}

/// The same thing without end, for whoever looks at what the kernel does meanwhile.
pub fn repeat(what: &str) -> Result<(), String> {
    let socket = UdpSocket::bind("127.0.0.1:0").map_err(|e| e.to_string())?;
    println!("ipc: {what}");
    loop {
        match what {
            "call" => drop(call(SYS_GETPPID, 0, 0, 0)),
            "ask" => drop(socket.local_addr()),
            "pong" => drop(ping_pong(1000)?),
            "tcp" => drop(loopback(4 << 20, 4 << 20)?),
            "selfish" => return question_among_the_selfish(300).map(|times| times.show("question among the selfish")),
            "pieces" => drop(loopback(1 << 20, 1 << 10)?),
            what => crate::scaling::repeat(what)?,
        }
    }
}

/// Measures everything.
pub fn show() -> Result<(), String> {
    println!("ipc: on processor {}", processor());
    Times::of(2000, || {
        call(SYS_GETPPID, 0, 0, 0);
        Ok(())
    })?.show("system call");
    let socket = UdpSocket::bind("127.0.0.1:0").map_err(|e| e.to_string())?;
    Times::of(1000, || socket.local_addr().map(drop).map_err(|e| e.to_string()))?.show("question to a server");
    let (times, apart) = ping_pong(1000)?;
    times.show(if apart { "two programs, two processors" } else { "two programs, one processor" });
    let (mut from, mut to) = std::io::pipe().map_err(|e| e.to_string())?;
    let through = Times::of(1000, || {
        to.write_all(&[7]).and_then(|()| from.read_exact(&mut [0])).map_err(|e| e.to_string())
    })?;
    through.show("through a pipe");
    println!("ipc: TCP inside the machine: {:.1} MiB/s", loopback(4 << 20, 4 << 20)?);
    for (name, piece) in [("16 KiB", 16 << 10), ("1 KiB", 1 << 10)] {
        println!("ipc: TCP, {name} at a time: {:.1} MiB/s", loopback(2 << 20, piece)?);
    }
    in_two_parts(100)?.show("TCP, a question in two parts");
    every_wait()?;
    question_among_the_selfish(300)?.show("question among the selfish");
    Ok(())
}
