//! A program that takes most of the memory of the machine, then forks.
//!
//! On a machine with more than 4 GiB, it does not fit below: an address that loses its high bits anywhere, in
//! the kernel or in the tables, makes two pages one, and the content says so.

use crate::cores::{call, child, wait};
use crate::raw::*;
use crate::security_and_phoenix::free_memory;
use exo_abi::numbers::{SYS_MMAP, SYS_MUNMAP};
use std::time::{Duration, Instant};

const PAGE: u64 = 4096;

struct Memory {
    start: u64,
    size: u64,
}

impl Memory {
    fn new(size: u64) -> Result<Self, String> {
        // SAFETY: a new mapping, that nothing else uses.
        let start = unsafe { syscall6(SYS_MMAP, 0, size, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, u64::MAX, 0) };
        if start <= 0 { Err(format!("mmap of {} MiB: {start}", size >> 20)) } else { Ok(Self { start: start as u64, size }) }
    }

    /// Two words of every `step`-th page, the first and the last, say which page it is and who wrote it.
    fn words(&self, step: u64) -> impl Iterator<Item = *mut u64> {
        let end = self.start + self.size;
        (self.start..end).step_by((step * PAGE) as usize).flat_map(|page| [page as *mut u64, (page + PAGE - 8) as *mut u64])
    }

    fn write(&self, step: u64, who: u64) {
        // SAFETY: words of this mapping, that only this thread uses.
        self.words(step).for_each(|at| unsafe { at.write_volatile(at as u64 ^ who) });
    }

    /// The first word that is not what `who` wrote.
    fn wrong(&self, step: u64, who: impl Fn(u64) -> u64) -> Result<(), String> {
        for at in self.words(step) {
            // SAFETY: as above.
            let found = unsafe { at.read_volatile() };
            let number = (at as u64 - self.start) / PAGE;
            if found != at as u64 ^ who(number) {
                return Err(format!("page {number} of {}: {found:#x} instead of {:#x}", self.size / PAGE, at as u64 ^ who(number)));
            }
        }
        Ok(())
    }
}

impl Drop for Memory {
    fn drop(&mut self) {
        call(SYS_MUNMAP, self.start, self.size, 0);
    }
}

pub fn run() -> Result<(), String> {
    const PARENT: u64 = 0x5A5A << 48;
    const CHILD: u64 = 0xC3C3 << 48;
    /// Pages that the child changes, one in so many.
    const CHANGED: u64 = 97;
    let before = free_memory();
    let memory = Memory::new(before / 8 * 5 / PAGE * PAGE)?;
    memory.write(1, PARENT);
    memory.wrong(1, |_| PARENT)?;
    exo_log_line(&format!("VAR-37: {} MiB of {} MiB, every page is itself", memory.size >> 20, before >> 20));

    let pid = child(|| {
        let is_a_copy = memory.wrong(13, |_| PARENT).is_ok();
        memory.write(CHANGED, CHILD);
        let is_mixed = memory.wrong(1, |number| if number % CHANGED == 0 { CHILD } else { PARENT }).is_ok();
        i32::from(!is_a_copy) | i32::from(!is_mixed) << 1
    })
    .map_err(|errno| format!("a program of {} MiB cannot fork: {errno}", memory.size >> 20))?;
    match wait(pid) {
        0 => {}
        status => return Err(format!("the copy is not one: status {status}")),
    }
    memory.wrong(1, |_| PARENT).map_err(|what| format!("the child has changed its parent: {what}"))?;
    // It is the only one that has these pages again: it writes in them without a copy.
    memory.write(CHANGED, CHILD);
    memory.wrong(1, |number| if number % CHANGED == 0 { CHILD } else { PARENT })?;
    drop(memory);

    let deadline = Instant::now() + Duration::from_secs(10);
    while free_memory() + (32 << 20) < before {
        if Instant::now() > deadline {
            return Err(format!("{} MiB never came back", (before - free_memory()) >> 20));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    Ok(())
}
