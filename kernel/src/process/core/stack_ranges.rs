//! Addresses of kernel stacks, used again and again. New ones for each thread would leave behind the page tables of
//! all the former stacks.

use crate::memory::virt::address_space::tlb::{shootdown_sync, TlbFlushType};
use crate::memory::virt::address_space::KERNEL_AS;
use alloc::vec::Vec;
use spin::Mutex;

/// Ranges that wait for one flush of all the processors.
const TOGETHER: usize = 32;

/// First addresses of ranges that all have the same size.
struct Ranges {
    /// Free, and forgotten by every processor.
    clean: Vec<u64>,
    /// Free, but a processor can still remember what was there.
    stale: Vec<u64>,
}

static RANGES: Mutex<Ranges> = Mutex::new(Ranges { clean: Vec::new(), stale: Vec::new() });

impl Ranges {
    fn take(&mut self, flush: impl FnOnce()) -> Option<u64> {
        if self.clean.is_empty() && self.stale.len() >= TOGETHER {
            flush();
            core::mem::swap(&mut self.clean, &mut self.stale);
        }
        self.clean.pop()
    }

    fn give(&mut self, start: u64) {
        // Without memory for the list, these addresses are lost: there are enough for 200 million stacks.
        if self.stale.try_reserve(1).is_ok() {
            self.stale.push(start);
        }
    }
}

/// A range of `pages` pages where nothing is mapped. All the callers ask for the same size.
pub fn take(pages: usize) -> Option<u64> {
    // SAFETY: forgetting is always allowed; the kernel lock is held, and this is not an interrupt.
    let flush = || unsafe { shootdown_sync(TlbFlushType::Global, crate::arch::x86_64::smp::smp_cpu_count()) };
    let used = RANGES.lock().take(flush);
    used.or_else(|| KERNEL_AS.reserve_vmalloc_pages(pages).ok().map(|start| start.as_u64()))
}

/// Gives back a range of [`take`], where nothing is mapped any more.
pub fn give(start: u64) {
    RANGES.lock().give(start);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_address_only_serves_again_once_forgotten() {
        let mut ranges = Ranges { clean: Vec::new(), stale: Vec::new() };
        let mut flushes = 0;
        for start in 0..TOGETHER as u64 - 1 {
            ranges.give(start);
        }
        assert_eq!(ranges.take(|| flushes += 1), None, "they are not forgotten yet");
        ranges.give(100);
        let taken: Vec<_> = core::iter::from_fn(|| ranges.take(|| flushes += 1)).collect();
        assert_eq!((taken.len(), flushes), (TOGETHER, 1));
        // Given back while clean ones are left: it waits for the next flush.
        for start in 0..2 * TOGETHER as u64 {
            ranges.give(start);
        }
        let first = ranges.take(|| flushes += 1);
        ranges.give(first.unwrap());
        assert_eq!(core::iter::from_fn(|| ranges.take(|| flushes += 1)).count(), 2 * TOGETHER - 1);
        assert_eq!(flushes, 2);
    }
}
