//! The low half of the address space belongs to programs, all of it, and the high half never does.

use crate::cores::{call, child, wait};
use crate::raw::*;
use exo_abi::numbers::{SYS_GETPID, SYS_MMAP, SYS_MUNMAP};

const PAGE: u64 = 4096;
const SIGSEGV: i64 = 11;
/// Where the kernel, the region shared by ExoPhoenix and the registers of the interrupt controllers are in the
/// memory of the machine: once, the kernel had them at the same addresses in the tables of every program.
const FORMER_KERNEL: (u64, u64) = (0x10_0000, 96 << 20);
const PLACES: [(u64, u64); 6] = [
    (0x1_0000, PAGE),
    (0xB_8000, PAGE),
    FORMER_KERNEL,
    (0xFEC0_0000, PAGE),
    (0xFED0_0000, PAGE),
    (0xFEE0_0000, PAGE),
];

fn fill(start: u64, size: u64, seed: u64) {
    for at in (start..start + size).step_by(16 * PAGE as usize) {
        // SAFETY: memory mapped by the caller, for writing.
        unsafe { (at as *mut u64).write_volatile(at ^ seed) };
    }
}

fn changed(start: u64, size: u64, seed: u64) -> Option<u64> {
    // SAFETY: memory mapped by the caller.
    (start..start + size).step_by(16 * PAGE as usize).find(|&at| unsafe { (at as *const u64).read_volatile() } != at ^ seed)
}

/// A program has its own memory where the kernel was, and the kernel works as before with these tables.
fn low_addresses() -> Result<(), String> {
    for (start, size) in PLACES {
        let rights = PROT_READ | PROT_WRITE;
        // SAFETY: this program has nothing there: its own addresses are above 4 GiB.
        let got = unsafe { syscall6(SYS_MMAP, start, size, rights, MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED, u64::MAX, 0) };
        if got != start as i64 {
            return Err(format!("{start:#x} is refused: {got}"));
        }
        fill(start, size, 0x5A5A);
    }
    // Interrupts, faults, other programs and a copy of this one, with these tables in use.
    for turn in 0..20u64 {
        let pid = child(|| {
            let (start, size) = FORMER_KERNEL;
            let is_a_copy = changed(start, size, 0x5A5A).is_none();
            fill(start, size, turn);
            i32::from(!is_a_copy || changed(start, size, turn).is_some())
        })?;
        std::thread::yield_now();
        match wait(pid) {
            0 => {}
            status => return Err(format!("a child with memory at the former place of the kernel: status {status}")),
        }
    }
    for (start, size) in PLACES {
        if let Some(at) = changed(start, size, 0x5A5A) {
            return Err(format!("{at:#x} has changed"));
        }
        match call(SYS_MUNMAP, start, size, 0) {
            0 => {}
            errno => return Err(format!("munmap {start:#x}: {errno}")),
        }
    }
    Ok(())
}

/// Reading, writing or running anything of the high half only ends the program.
fn high_addresses() -> Result<(), String> {
    const LAST_REGION: u64 = 0xFFFF_FF80_0000_0000;
    let mut places = vec![
        0xFFFF_8000_0000_0000,
        0xFFFF_8000_0010_0000,
        0xFFFF_C000_0000_0000,
        0xFFFF_EFFF_FFFF_F000,
        LAST_REGION,
        0xFFFF_FFFF_8010_0000,
        0xFFFF_FFFF_FFFF_F000,
    ];
    // The kernel is at a multiple of 2 MiB in the last region: a guess has one chance in 250,000.
    places.extend((0..24u64).map(|i| LAST_REGION + (i * 10_009 % 260_000) * (2 << 20) + (2 << 20)));
    for at in places {
        let ways: [(&str, fn(u64)); 3] = [
            // SAFETY: none. This is what the kernel must stop.
            ("read", |at| unsafe { std::hint::black_box((at as *const u8).read_volatile()); }),
            // SAFETY: as above.
            ("written", |at| unsafe { (at as *mut u8).write_volatile(0) }),
            // SAFETY: as above.
            ("run", |at| unsafe { std::mem::transmute::<u64, extern "C" fn()>(at)() }),
        ];
        for (what, way) in ways {
            let status = wait(child(|| {
                way(at);
                0
            })?);
            if status & 0x7F != SIGSEGV {
                return Err(format!("{at:#x} can be {what}: status {status}"));
            }
        }
        // SAFETY: nothing is there for this program, and nothing may be put there.
        let got = unsafe { syscall6(SYS_MMAP, at & !(PAGE - 1), PAGE, PROT_READ, MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED, u64::MAX, 0) };
        if got >= 0 {
            return Err(format!("a program has {at:#x} for itself"));
        }
    }
    if call(SYS_GETPID, 0, 0, 0) > 0 { Ok(()) } else { Err("the kernel does not answer any more".into()) }
}

pub fn run() -> Result<(), String> {
    low_addresses()?;
    high_addresses()
}
