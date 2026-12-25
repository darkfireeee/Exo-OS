//! What several processors do together, compared with a single one.

use crate::cores::{call, child, wait, Shared};
use crate::raw::*;
use exo_abi::numbers::*;
use std::io::{Read, Seek, Write};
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

fn file(who: usize) {
    use std::cell::RefCell;
    thread_local!(static FILE: RefCell<Option<std::fs::File>> = const { RefCell::new(None) });
    FILE.with_borrow_mut(|file| {
        let file = file.get_or_insert_with(|| {
            let path = format!("/tmp/scaling-{who}");
            let mut file = std::fs::File::options().read(true).write(true).create(true).truncate(true).open(path).expect("a file");
            file.write_all(&[7; 16384]).expect("to write");
            file
        });
        file.rewind().and_then(|()| file.read_exact(&mut [0; 16384])).expect("to read");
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
        "file" => file(0),
        "process" => process(0),
        _ => return Err(format!("{what}: unknown")),
    }
    Ok(())
}

pub fn show() -> Result<(), String> {
    let works: [(&str, Work); 7] = [
        ("compute", compute),
        ("small system call", small_call),
        ("clock", clock),
        ("32 pages of memory", memory),
        ("16 KiB of a file", file),
        ("a process", process),
        ("compute again", compute),
    ];
    for (name, work) in works {
        let counts = [1, 2, 3].map(|count| turns(count, work));
        let [one, two, three] = [counts[0].clone()?, counts[1].clone()?, counts[2].clone()?];
        let gain = |many: u64| many as f64 / one as f64;
        println!("scaling: {name}: {:.1} us alone; 2 programs x {:.2}, 3 x {:.2}", TIME.as_micros() as f64 / one as f64, gain(two), gain(three));
    }
    Ok(())
}
