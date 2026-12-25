//! Many programs ask the same server at once, from every processor. It goes from one to the other to answer them.

use crate::cores::{call, child, processor, wait};
use exo_abi::errno::EPERM;
use exo_abi::numbers::*;
use std::net::UdpSocket;
use std::time::{Duration, Instant};

const ASKERS: usize = 8;
const QUESTIONS: usize = 400;

/// Asks which port each of its sockets has. The answer of somebody else, or an old one, is seen at once.
fn ask(questions: usize) -> i32 {
    let sockets: Vec<UdpSocket> = (0..3).filter_map(|_| UdpSocket::bind("127.0.0.1:0").ok()).collect();
    let ports: Vec<u16> = sockets.iter().filter_map(|socket| Some(socket.local_addr().ok()?.port())).collect();
    if ports.len() != 3 || ports[0] == ports[1] || ports[1] == ports[2] {
        return 2;
    }
    for i in 0..questions {
        match sockets[i % 3].local_addr() {
            Ok(address) if address.port() == ports[i % 3] => {}
            Ok(_) => return 3,
            Err(_) => return 4,
        }
    }
    0
}

pub fn run() -> Result<(), String> {
    // Only the network server may wake those who wait for the network.
    let handles = [0u32; 65];
    for (at, count) in [(handles.as_ptr() as u64, 1), (handles.as_ptr() as u64, 65), (1, 64), (u64::MAX, u64::MAX), (0, 0)] {
        let answer = call(SYS_NET_READY, at, count, 0);
        if answer != EPERM {
            return Err(format!("a program told the network that {count} sockets are ready: {answer}"));
        }
    }
    let began = Instant::now();
    let mut askers = Vec::new();
    for _ in 0..ASKERS {
        askers.push(child(|| ask(QUESTIONS))?);
    }
    // Others are killed at any moment, most of them while the server works for them.
    for round in 0..30u64 {
        let victim = child(|| ask(usize::MAX))?;
        std::thread::sleep(Duration::from_millis(5 + round * 7 % 40));
        call(SYS_KILL, victim, 9, 0);
        let status = wait(victim);
        if status != 9 {
            return Err(format!("the asker that was killed: status {status:#x}"));
        }
    }
    let statuses: Vec<i64> = askers.into_iter().map(wait).collect();
    if statuses.iter().any(|&status| status != 0) {
        return Err(format!("askers: {statuses:x?} (0x300: the answer of another one)"));
    }
    // The server is in good health, and its own clocks still run wherever it is: a connection to nobody ends.
    let time = began.elapsed();
    if ask(100) != 0 {
        return Err("after the crowd, the server does not answer well".into());
    }
    let alone = Instant::now();
    if std::net::TcpStream::connect(("127.0.0.1", 9)).is_ok() || alone.elapsed() > Duration::from_secs(5) {
        return Err(format!("a connection to nobody took {:?}", alone.elapsed()));
    }
    println!("VAR-40: {} questions in {time:?}, seen from processor {}", ASKERS * QUESTIONS, processor());
    Ok(())
}
