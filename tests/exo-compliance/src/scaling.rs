//! What several processors do together, compared with a single one.

use crate::cores::{call, child, wait, Shared};
use crate::raw::*;
use exo_abi::numbers::*;
use std::cell::RefCell;
use std::fs::File;
use std::io::{PipeReader, PipeWriter, Read, Seek, Write};
use std::os::unix::net::UnixStream;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

const TIME: Duration = Duration::from_millis(150);

/// Does something once. The number is that of the program.
type Work = fn(usize);

fn compute(_: usize) {
    let mut x = 1.0f64;
    for _ in 0..2000 {
        x = (x + 1.5).sqrt();
    }
    std::hint::black_box(x);
}

fn small_call(_: usize) {
    call(SYS_GETPPID, 0, 0, 0);
}

fn clock(_: usize) {
    let mut now = [0u64; 2];
    call(SYS_CLOCK_GETTIME, 1, now.as_mut_ptr() as u64, 0);
}

/// 32 new pages, touched and given back.
fn memory(_: usize) {
    // SAFETY: a new mapping, that nothing else uses.
    let at = unsafe { syscall6(SYS_MMAP, 0, 32 * 4096, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, u64::MAX, 0) } as u64;
    for page in 0..32 {
        // SAFETY: inside the mapping.
        unsafe { ((at + page * 4096) as *mut u8).write_volatile(1) };
    }
    call(SYS_MUNMAP, at, 32 * 4096, 0);
}

/// A file of its own for each program, of 16 KiB.
fn with_file(who: usize, work: impl FnOnce(&mut File) -> std::io::Result<()>) {
    thread_local!(static FILE: RefCell<Option<File>> = const { RefCell::new(None) });
    FILE.with_borrow_mut(|file| {
        let file = file.get_or_insert_with(|| {
            let path = format!("/tmp/scaling-{who}");
            let mut file = File::options().read(true).write(true).create(true).truncate(true).open(path).expect("a file");
            file.write_all(&[7; 16384]).expect("to write");
            file
        });
        file.rewind().and_then(|()| work(file)).expect("a file that works");
    });
}

fn read_file(who: usize) {
    with_file(who, |file| file.read_exact(&mut [0; 16384]));
}

fn write_file(who: usize) {
    with_file(who, |file| file.write_all(&[9; 16384]));
}

/// 512 bytes that come back at once.
fn pipe(_: usize) {
    thread_local!(static ENDS: (PipeReader, PipeWriter) = std::io::pipe().expect("a pipe"));
    ENDS.with(|(from, to)| {
        let (mut from, mut to) = (from, to);
        to.write_all(&[5; 512]).and_then(|()| from.read_exact(&mut [0; 512])).expect("a pipe that works");
    });
}

fn socket(_: usize) {
    thread_local!(static ENDS: (UnixStream, UnixStream) = UnixStream::pair().expect("a pair"));
    ENDS.with(|(a, b)| {
        let (mut from, mut to) = (a, b);
        to.write_all(&[5; 512]).and_then(|()| from.read_exact(&mut [0; 512])).expect("a socket that works");
    });
}

fn process(_: usize) {
    if let Ok(pid) = child(|| 0) {
        wait(pid);
    }
}

/// Turns of `work` in all, by `count` programs at the same time.
fn turns(count: usize, work: Work) -> Result<u64, String> {
    let shared = Shared::new()?;
    let start = shared.word(0);
    let mut pids = Vec::new();
    for who in 0..count {
        let done = shared.word(8 * (who + 1));
        pids.push(child(|| {
            work(who);
            while start.load(Ordering::Acquire) == 0 {
                std::hint::spin_loop();
            }
            let began = Instant::now();
            let mut turns = 0;
            while began.elapsed() < TIME {
                for _ in 0..4 {
                    work(who);
                }
                turns += 4;
            }
            done.store(turns, Ordering::Release);
            0
        })?);
    }
    std::thread::sleep(Duration::from_millis(30));
    start.store(1, Ordering::Release);
    if let Some(status) = pids.into_iter().map(wait).find(|&status| status != 0) {
        return Err(format!("status {status:#x}"));
    }
    Ok((0..count).map(|who| shared.word(8 * (who + 1)).load(Ordering::Acquire)).sum())
}

/// One of them, for whoever looks at what the kernel does meanwhile.
pub fn repeat(what: &str) -> Result<(), String> {
    match what {
        "memory" => memory(0),
        "file" => read_file(0),
        "write" => write_file(0),
        "pipe" => pipe(0),
        "socket" => socket(0),
        "process" => process(0),
        _ => return Err(format!("{what}: unknown")),
    }
    Ok(())
}

/// All of them, or only those whose name has `what` in it.
pub fn show(what: &str) -> Result<(), String> {
    let works: [(&str, Work); 10] = [
        ("compute", compute),
        ("small system call", small_call),
        ("clock", clock),
        ("32 pages of memory", memory),
        ("16 KiB from a file", read_file),
        ("16 KiB to a file", write_file),
        ("512 bytes through a pipe", pipe),
        ("512 bytes through a socket", socket),
        ("a process", process),
        ("compute again", compute),
    ];
    for (name, work) in works.into_iter().filter(|(name, _)| name.contains(what)) {
        let counts = [1, 2, 3].map(|count| turns(count, work));
        let [one, two, three] = [counts[0].clone()?, counts[1].clone()?, counts[2].clone()?];
        let gain = |many: u64| many as f64 / one as f64;
        println!("scaling: {name}: {:.1} us alone; 2 programs x {:.2}, 3 x {:.2}", TIME.as_micros() as f64 / one as f64, gain(two), gain(three));
    }
    Ok(())
}
