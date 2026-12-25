//! The bytes of TCP connections, that the kernel copies straight into the memory of the network server.

use crate::cores::{call, child, wait};
use crate::raw::*;
use exo_abi::numbers::*;
use std::io::{ErrorKind, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::os::fd::AsRawFd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const EACCES: i64 = -13;
const EFAULT: i64 = -14;
const EPIPE: i64 = -32;
const ECONNRESET: i64 = -104;

type Answer = Result<(), String>;

fn text(e: std::io::Error) -> String {
    e.to_string()
}

fn pair() -> Result<(TcpStream, TcpStream), String> {
    let listener = TcpListener::bind("127.0.0.1:0").map_err(text)?;
    let one = TcpStream::connect(listener.local_addr().map_err(text)?).map_err(text)?;
    Ok((one, listener.accept().map_err(text)?.0))
}

/// Byte number `i` of a stream: one that is lost, moved or repeated shows at once.
fn byte(i: usize) -> u8 {
    (i as u32).wrapping_mul(0x9E37_79B1).to_be_bytes()[0]
}

struct Random(u64);

impl Random {
    fn below(&mut self, end: usize) -> usize {
        self.0 = self.0.wrapping_mul(0xD1B5_4A32_D192_ED03).wrapping_add(0x9E37_79B9).rotate_left(23);
        (self.0 >> 20) as usize % end
    }
}

/// Pieces of every size, both ways at once.
fn every_byte_arrives_in_order() -> Answer {
    const SIZE: usize = 2 << 20;
    let send = |mut to: &TcpStream, seed| -> Answer {
        let (mut random, mut sent) = (Random(seed), 0);
        while sent < SIZE {
            let most = [40, 5000, 150_000][random.below(3)];
            let piece: Vec<u8> = (sent..(sent + 1 + random.below(most)).min(SIZE)).map(byte).collect();
            to.write_all(&piece).map_err(text)?;
            sent += piece.len();
        }
        to.shutdown(Shutdown::Write).map_err(text)
    };
    let receive = |mut from: &TcpStream, seed| -> Answer {
        let (mut random, mut got, mut block) = (Random(seed), 0, vec![0; 150_000]);
        loop {
            let most = [40, 5000, 150_000][random.below(3)];
            let room = 1 + random.below(most);
            if random.below(5) == 0 {
                let size = from.peek(&mut block[..room]).map_err(text)?;
                if (0..size).any(|i| block[i] != byte(got + i)) {
                    return Err(format!("peek shows other bytes than those after {got}"));
                }
            }
            let size = from.read(&mut block[..room]).map_err(text)?;
            if let Some(i) = (0..size).find(|&i| block[i] != byte(got + i)) {
                return Err(format!("byte {} is {}, not {}", got + i, block[i], byte(got + i)));
            }
            got += size;
            if size == 0 {
                return if got == SIZE { Ok(()) } else { Err(format!("{got} bytes of {SIZE}")) };
            }
        }
    };
    let (a, b) = pair()?;
    std::thread::scope(|scope| {
        let sides = [scope.spawn(|| send(&a, 1)), scope.spawn(|| receive(&b, 2)), scope.spawn(|| send(&b, 3)), scope.spawn(|| receive(&a, 4))];
        sides.into_iter().try_for_each(|side| side.join().map_err(|_| "crashed")?)
    })
}

/// The memory of a program changes while it is sent: only its own bytes may be wrong, never their number nor those of
/// the others.
fn the_memory_changes_meanwhile() -> Answer {
    const BODY: usize = 60_000;
    const ROUNDS: u32 = 60;
    let (mut a, mut b) = pair()?;
    let body = vec![0u8; BODY];
    let (at, over) = (body.as_ptr() as usize, AtomicBool::new(false));
    std::thread::scope(|scope| {
        scope.spawn(|| {
            let mut value = 0xFFu8;
            while !over.load(Ordering::Relaxed) {
                for i in (0..BODY).step_by(61) {
                    // SAFETY: inside `body`, that lives longer. That it is being read is the point.
                    unsafe { ((at + i) as *mut u8).write_volatile(value) };
                }
                value = !value;
            }
        });
        let reader = scope.spawn(move || -> Answer {
            let mut block = vec![0; BODY];
            for round in 0..ROUNDS {
                let mut head = [0; 4];
                b.read_exact(&mut head).and_then(|()| b.read_exact(&mut block)).map_err(text)?;
                if u32::from_le_bytes(head) != round || block.iter().any(|&byte| byte != 0 && byte != 0xFF) {
                    return Err(format!("round {round}: {head:?}"));
                }
            }
            Ok(())
        });
        let sent = (0..ROUNDS).try_for_each(|round| {
            a.write_all(&round.to_le_bytes())?;
            // SAFETY: as above.
            a.write_all(unsafe { std::slice::from_raw_parts(at as *const u8, BODY) })
        });
        over.store(true, Ordering::Relaxed);
        sent.map_err(text).and(reader.join().map_err(|_| "crashed")?)
    })
}

/// Memory that is not there, wholly or in part: what the kernel says is what the other side gets.
fn addresses_that_are_wrong() -> Answer {
    let (a, mut b) = pair()?;
    let fd = a.as_raw_fd() as u64;
    // SAFETY: two new pages. The second one becomes forbidden, and stays: nobody else can get its address.
    let page = unsafe { syscall6(SYS_MMAP, 0, 8192, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, u64::MAX, 0) } as u64;
    call(SYS_MPROTECT, page + 4096, 4096, 0);
    // SAFETY: the first page is ours.
    unsafe { (page as *mut u8).write_bytes(7, 4096) };
    let mut expected = Vec::new();
    for (address, size) in [(0xFFFF_8000_0000_0000, 100), (page + 4096, 100), (page + 4000, 200), (page, 8192), (page + 96, 4000)] {
        let sent = call(SYS_WRITE, fd, address, size);
        if sent > 4096 || sent < 0 && sent != EFAULT {
            return Err(format!("write of {size} at {address:#x}: {sent}"));
        }
        expected.resize(expected.len() + sent.max(0) as usize, 7u8);
        call(SYS_WRITE, fd, b"mark".as_ptr() as u64, 4);
        expected.extend(b"mark");
    }
    let mut got = vec![0; expected.len()];
    b.read_exact(&mut got).map_err(text)?;
    if got != expected {
        return Err("a write that failed has changed the stream".into());
    }
    // A read that fails loses nothing.
    b.write_all(b"still here").map_err(text)?;
    let mut waiting = [0u8; 10];
    a.peek(&mut waiting).map_err(text)?;
    for address in [0xFFFF_8000_0000_0000, page + 4096] {
        let read = call(SYS_READ, fd, address, 10);
        if read != EFAULT {
            return Err(format!("read to {address:#x}: {read}"));
        }
    }
    (&a).read_exact(&mut waiting).map_err(text)?;
    if &waiting == b"still here" { Ok(()) } else { Err(format!("a read that failed took bytes: {waiting:?}")) }
}

/// Connections come and go, in the same places of memory, while programs are killed in the middle of a read. Each one
/// only ever sees its own number.
fn the_bytes_of_the_others(rounds: u32, me: u8) -> Answer {
    let mut random = Random(me.into());
    for round in 0..rounds {
        let mark = me ^ (round as u8) << 4;
        let (mut a, mut b) = pair()?;
        let size = 1 + random.below(30_000);
        a.write_all(&vec![mark; size]).map_err(text)?;
        // Often, some bytes are left behind, for the next connection to find.
        let wanted = if random.below(3) == 0 { size / 2 } else { size };
        let mut got = vec![0; wanted];
        b.read_exact(&mut got).map_err(text)?;
        if let Some(other) = got.iter().find(|&&byte| byte != mark) {
            return Err(format!("the bytes {other:#x} of somebody else instead of {mark:#x}"));
        }
        if random.below(2) == 0 {
            drop(a);
        }
    }
    Ok(())
}

fn many_connections() -> Answer {
    let run = |me: u8, rounds| move || the_bytes_of_the_others(rounds, me).map_or_else(|error| { eprintln!("VAR-41: {error}"); 1 }, |()| 0);
    let steady = (1..=4).map(|me| child(run(me, 25))).collect::<Result<Vec<_>, _>>()?;
    for round in 0..12u64 {
        let victim = child(run(9, u32::MAX))?;
        std::thread::sleep(Duration::from_millis(15 + round * 11 % 40));
        call(SYS_KILL, victim, 9, 0);
        if wait(victim) != 9 {
            return Err("one of them stopped before it was killed".into());
        }
    }
    let statuses: Vec<i64> = steady.into_iter().map(wait).collect();
    if statuses.iter().all(|&status| status == 0) { Ok(()) } else { Err(format!("connections: {statuses:x?}")) }
}

/// A process that has lost the network sends nothing more, even by a connection that was open, its own or not.
fn a_process_that_is_punished() -> Answer {
    const WITHOUT_INET: u64 = 0x1_E45F;
    let (mut a, mut b) = pair()?;
    a.write_all(b"before").map_err(text)?;
    b.read_exact(&mut [0; 6]).map_err(text)?;
    let status = wait(child(|| {
        let own = pair().ok();
        // SAFETY: only takes rights away from this child.
        if unsafe { syscall2(SYS_EXO_PLEDGE, WITHOUT_INET, 0) } != 0 {
            return 2;
        }
        let refused = |fd: &TcpStream| call(SYS_WRITE, fd.as_raw_fd() as u64, b"after".as_ptr() as u64, 5) == EACCES;
        match own {
            Some((mine, _peer)) if refused(&mine) => i32::from(!refused(&a)) * 4,
            _ => 3,
        }
    })?);
    if status != 0 {
        return Err(format!("sent although it may not: {status:#x}"));
    }
    a.write_all(b"parent").map_err(text)?;
    let mut got = [0; 6];
    b.read_exact(&mut got).map_err(text)?;
    if &got == b"parent" { Ok(()) } else { Err(format!("the peer got {got:?}")) }
}

/// Full, empty, late, half closed, cut: as everywhere.
fn limits_and_ends() -> Answer {
    let (mut a, mut b) = pair()?;
    a.set_nonblocking(true).map_err(text)?;
    let (mut sent, block) = (0, vec![5u8; 70_000]);
    let error = loop {
        match a.write(&block) {
            Ok(size) if sent < 8 << 20 => sent += size,
            Ok(_) => return Err("a connection that nobody reads has no end".into()),
            Err(error) => break error.kind(),
        }
    };
    a.set_nonblocking(false).map_err(text)?;
    let began = Instant::now();
    a.set_write_timeout(Some(Duration::from_millis(60))).map_err(text)?;
    let late = loop {
        // The peer may have taken a little more meanwhile.
        match a.write(&[5; 5000]) {
            Ok(size) => sent += size,
            Err(error) => break error.kind(),
        }
    };
    if error != ErrorKind::WouldBlock || late != ErrorKind::WouldBlock || began.elapsed() < Duration::from_millis(60) {
        return Err(format!("full: {error:?}, {late:?} after {:?}", began.elapsed()));
    }
    let mut left = vec![0; sent];
    b.read_exact(&mut left).map_err(text)?;
    b.set_read_timeout(Some(Duration::from_millis(60))).map_err(text)?;
    if left.iter().any(|&byte| byte != 5) || !matches!(b.read(&mut [0; 9]), Err(error) if error.kind() == ErrorKind::WouldBlock) {
        return Err("more came out than went in, or something else".into());
    }
    // The end of one direction leaves the other one open.
    b.set_read_timeout(None).map_err(text)?;
    a.write_all(b"last").and_then(|()| a.shutdown(Shutdown::Write)).map_err(text)?;
    let mut last = Vec::new();
    b.read_to_end(&mut last).map_err(text)?;
    let answer: Vec<u8> = (0..400_000).map(byte).collect();
    let back = std::thread::scope(|scope| {
        scope.spawn(|| b.write_all(&answer).and_then(|()| b.shutdown(Shutdown::Write)));
        let mut back = Vec::new();
        a.read_to_end(&mut back).map(|_| back)
    });
    if last != b"last" || back.map_err(text)? != answer {
        return Err("half of a connection was lost".into());
    }
    // A peer that leaves without having read everything.
    let (mut a, b) = pair()?;
    a.write_all(&[1; 100_000]).map_err(text)?;
    drop(b);
    let read = a.read(&mut [0; 10]).map_err(|error| error.kind());
    // The error, not the signal.
    let send = || {
        let (fd, block) = (a.as_raw_fd() as u64, [1u8; 1000]);
        // SAFETY: the kernel reads 1000 bytes.
        unsafe { syscall6(SYS_SENDTO, fd, block.as_ptr() as u64, 1000, MSG_NOSIGNAL.into(), 0, 0) }
    };
    let written = (0..200).map(|_| send()).find(|&sent| sent < 0);
    match (read, written) {
        (Err(ErrorKind::ConnectionReset), Some(EPIPE | ECONNRESET)) => Ok(()),
        other => Err(format!("a peer that has left: {other:?}")),
    }
}

pub fn run() -> Result<(), String> {
    let tests: [(&str, fn() -> Answer); 6] = [
        ("every byte", every_byte_arrives_in_order),
        ("changing memory", the_memory_changes_meanwhile),
        ("wrong addresses", addresses_that_are_wrong),
        ("many connections", many_connections),
        ("punished", a_process_that_is_punished),
        ("limits and ends", limits_and_ends),
    ];
    for (name, test) in tests {
        let began = Instant::now();
        test().map_err(|error| format!("{name}: {error}"))?;
        println!("VAR-41: {name} ({:?})", began.elapsed());
    }
    Ok(())
}
