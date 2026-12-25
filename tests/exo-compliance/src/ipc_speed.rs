//! How long a program waits for another one.

use crate::cores::{call, child, processor, wait};
use exo_abi::numbers::*;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream, UdpSocket};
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
        let [half, most, all] = [50, 95, 100].map(|percent| self.at(percent).as_nanos() as f64 / 1000.0);
        println!("ipc: {name}: {half:.1} us, 95 % under {most:.1}, longest {all:.1}");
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

/// `size` bytes from one thread to another by the network server, in MiB per second.
fn loopback(size: usize) -> Result<f64, String> {
    let io = |e: std::io::Error| e.to_string();
    let listener = TcpListener::bind("127.0.0.1:0").map_err(io)?;
    let address = listener.local_addr().map_err(io)?;
    let sender = std::thread::spawn(move || -> std::io::Result<()> {
        TcpStream::connect(address)?.write_all(&vec![0x5A; size])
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

/// The same thing without end, for whoever looks at what the kernel does meanwhile.
pub fn repeat(what: &str) -> Result<(), String> {
    let socket = UdpSocket::bind("127.0.0.1:0").map_err(|e| e.to_string())?;
    println!("ipc: {what}");
    loop {
        match what {
            "call" => drop(call(SYS_GETPPID, 0, 0, 0)),
            "ask" => drop(socket.local_addr()),
            "pong" => drop(ping_pong(1000)?),
            "tcp" => drop(loopback(4 << 20)?),
            _ => return Err(format!("{what}: unknown")),
        }
    }
}

/// Measures everything.
pub fn show() -> Result<(), String> {
    println!("ipc: on processor {}", processor());
    Times::of(2000, || Ok(drop(call(SYS_GETPPID, 0, 0, 0))))?.show("system call");
    let socket = UdpSocket::bind("127.0.0.1:0").map_err(|e| e.to_string())?;
    Times::of(1000, || socket.local_addr().map(drop).map_err(|e| e.to_string()))?.show("question to a server");
    let (times, apart) = ping_pong(1000)?;
    times.show(if apart { "two programs, two processors" } else { "two programs, one processor" });
    let (mut from, mut to) = std::io::pipe().map_err(|e| e.to_string())?;
    let through = Times::of(1000, || {
        to.write_all(&[7]).and_then(|()| from.read_exact(&mut [0])).map_err(|e| e.to_string())
    })?;
    through.show("through a pipe");
    println!("ipc: TCP inside the machine: {:.1} MiB/s", loopback(4 << 20)?);
    Ok(())
}
