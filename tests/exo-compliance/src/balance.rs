//! Programs go from one processor to another: because they wait, because they are told to, and while they compute.

use crate::cores::{call, child, processor, wait, Shared};
use exo_abi::errno::{EFAULT, EINVAL};
use exo_abi::numbers::*;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

type Answer = Result<(), String>;

fn allowed(pid: u64) -> Result<u64, i64> {
    let mut mask = 0u64;
    match call(SYS_SCHED_GETAFFINITY, pid, 8, &raw mut mask as u64) {
        8 => Ok(mask),
        errno => Err(errno),
    }
}

fn allow(pid: u64, mask: u64) -> i64 {
    call(SYS_SCHED_SETAFFINITY, pid, 8, &raw const mask as u64)
}

/// What a program computes, with every kind of register. The same everywhere, if none of them is ever lost.
fn compute(turns: u32) -> u64 {
    let (mut a, mut b, mut c, mut d) = (1.0f64, 0.5f64, 3.0f32, 0x9E37_79B9_7F4A_7C15u64);
    let mut table = [0u64; 64];
    for i in 0..turns {
        a = (a * 1.000_000_1 + b).sqrt() + 1.0;
        b = (b + a) * 0.25 - f64::from(c) * 0.001;
        c = c.mul_add(0.999, 0.01) + (i % 7) as f32;
        d = d.rotate_left(i % 63) ^ a.to_bits() ^ u64::from(c.to_bits());
        table[(d % 64) as usize] ^= d.wrapping_mul(b.to_bits() | 1);
    }
    table.iter().fold(d, |sum, &word| sum.rotate_left(5) ^ word)
}

/// Nobody waits while a processor does nothing, however the others stop.
fn no_processor_is_left_idle(count: u64) -> Answer {
    let shared = Shared::new()?;
    let mut pids = Vec::new();
    for i in 0..2 * count as usize {
        let word = shared.word(i);
        pids.push(child(|| loop {
            compute(200);
            word.fetch_add(1, Ordering::Relaxed);
            // Which processor, in the upper half.
            shared.word(100 + i).store(u64::from(processor()), Ordering::Relaxed);
        })?);
    }
    std::thread::sleep(Duration::from_millis(150));
    // Those that stay all have the same processor, or nearly.
    let place = |i: usize| shared.word(100 + i).load(Ordering::Relaxed);
    let mut order: Vec<usize> = (0..pids.len()).collect();
    order.sort_by_key(|&i| place(i));
    let (stay, stop) = order.split_at(count as usize);
    for &i in stop {
        call(SYS_KILL, pids[i], 9, 0);
        wait(pids[i]);
    }
    let before: Vec<u64> = stay.iter().map(|&i| shared.word(i).load(Ordering::Relaxed)).collect();
    std::thread::sleep(Duration::from_millis(400));
    let done: Vec<u64> = stay.iter().zip(before).map(|(&i, before)| shared.word(i).load(Ordering::Relaxed) - before).collect();
    let mut places: Vec<u64> = stay.iter().map(|&i| place(i)).collect();
    for &i in stay {
        call(SYS_KILL, pids[i], 9, 0);
        wait(pids[i]);
    }
    places.sort_unstable();
    places.dedup();
    let (least, most) = (*done.iter().min().unwrap(), *done.iter().max().unwrap());
    // This program and the servers also want to run now and then.
    if places.len() as u64 + 1 < count || least * 3 < most {
        return Err(format!("{count} programs on processors {places:?}, that did {done:?}"));
    }
    Ok(())
}

/// Two programs compute while they are sent from one processor to the next, as fast as possible.
fn moved_while_they_compute(count: u64) -> Answer {
    const TURNS: u32 = 3_000_000;
    let expected = compute(TURNS);
    let shared = Shared::new()?;
    let mut pids = Vec::new();
    for i in 0..2 {
        pids.push(child(|| {
            let result = compute(TURNS);
            shared.word(i).store(result, Ordering::Release);
            0
        })?);
    }
    let (mut moves, began) = (0u64, Instant::now());
    while pids.iter().enumerate().any(|(i, _)| shared.word(i).load(Ordering::Acquire) == 0) {
        for &pid in &pids {
            if allow(pid, 1 << (moves % count)) == 0 {
                moves += 1;
            }
        }
        if began.elapsed() > Duration::from_secs(60) {
            return Err("they never end".into());
        }
        std::thread::sleep(Duration::from_micros(300));
    }
    let statuses: Vec<i64> = pids.into_iter().map(wait).collect();
    let results = [0, 1].map(|i| shared.word(i).load(Ordering::Acquire));
    if statuses != [0, 0] || results != [expected; 2] || moves < 50 {
        return Err(format!("after {moves} moves: {results:x?} instead of {expected:x}, {statuses:?}"));
    }
    println!("VAR-42: {moves} moves in {:?}", began.elapsed());
    Ok(())
}

/// Two programs wait for each other all the time, and are moved meanwhile. A wake-up that is lost stops them.
fn moved_while_they_sleep(count: u64) -> Answer {
    let io = |e: std::io::Error| e.to_string();
    let (mut mine, mut its) = UnixStream::pair().map_err(io)?;
    let pid = child(|| {
        let mut number = [0; 4];
        while its.read_exact(&mut number).is_ok() && number != [0; 4] {
            if its.write_all(&number).is_err() {
                return 1;
            }
        }
        0
    })?;
    mine.set_read_timeout(Some(Duration::from_secs(20))).map_err(io)?;
    for i in 1..=1500u32 {
        if i % 3 == 0 {
            allow(pid, 1 << (u64::from(i) % count));
        }
        if i % 5 == 0 {
            allow(0, 1 << (u64::from(i / 5) % count));
        }
        let mut answer = [0; 4];
        mine.write_all(&i.to_le_bytes()).and_then(|()| mine.read_exact(&mut answer)).map_err(|e| format!("turn {i}: {e}"))?;
        if answer != i.to_le_bytes() {
            return Err(format!("turn {i}: {answer:?}"));
        }
    }
    mine.write_all(&[0; 4]).map_err(io)?;
    allow(0, u64::MAX);
    match wait(pid) {
        0 => Ok(()),
        status => Err(format!("status {status:#x}")),
    }
}

/// What a program asks for is what it gets, also for its children, and nobody can ask for nonsense.
fn told_where_to_run(count: u64) -> Answer {
    let all = allowed(0).map_err(|errno| format!("getaffinity: {errno}"))?;
    if all != (1 << count) - 1 {
        return Err(format!("{count} processors, but {all:#b}"));
    }
    for round in 0..40u64 {
        let wanted = round % count;
        let answer = allow(0, 1 << wanted);
        // At once, and for as long as it is not told otherwise.
        let seen: Vec<u32> = (0..20).map(|_| processor()).collect();
        if answer != 0 || seen.iter().any(|&cpu| u64::from(cpu) != wanted) {
            return Err(format!("told to run on {wanted} ({answer}), was on {seen:?}"));
        }
    }
    allow(0, 1 << (count - 1));
    let status = wait(child(|| {
        let own = std::thread::spawn(processor).join().unwrap_or(99);
        i32::from(allowed(0) != Ok(1 << (count - 1)) || u64::from(own) != count - 1 || u64::from(processor()) != count - 1)
    })?);
    let answers = [
        ("nowhere", allow(0, 0), EINVAL),
        ("a processor that is not there", allow(0, 1 << 63), EINVAL),
        ("half a word", call(SYS_SCHED_SETAFFINITY, 0, 4, &all as *const _ as u64), EINVAL),
        ("a wrong address", call(SYS_SCHED_SETAFFINITY, 0, 8, 0xFFFF_8000_0000_0000), EFAULT),
        ("nobody", allow(4_000_000, 1), -3),
    ];
    let wrong = answers.iter().find(|(_, got, expected)| got != expected);
    let kept = allowed(0);
    allow(0, all);
    match wrong {
        _ if status != 0 => Err(format!("a child ran elsewhere: {status:#x}")),
        Some((name, got, _)) => Err(format!("{name}: {got}")),
        None if kept != Ok(1 << (count - 1)) => Err(format!("a refusal changed something: {kept:?}")),
        None => Ok(()),
    }
}

pub fn run() -> Result<(), String> {
    let count = std::thread::available_parallelism().map_or(1, |count| count.get() as u64);
    if count < 2 {
        return Err("this needs several processors".into());
    }
    let tests: [(&str, fn(u64) -> Answer); 4] = [
        ("told where to run", told_where_to_run),
        ("moved while they compute", moved_while_they_compute),
        ("moved while they sleep", moved_while_they_sleep),
        ("no idle processor", no_processor_is_left_idle),
    ];
    for (name, test) in tests {
        let began = Instant::now();
        test(count).map_err(|error| format!("{name}: {error}"))?;
        println!("VAR-42: {name} ({:?})", began.elapsed());
    }
    Ok(())
}
