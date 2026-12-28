//! The code of the kernel and two copies of it: what two of the three say is right.
//!
//! Everything that comes after a fault runs this code, so it is the first thing to be repaired. This uses nothing of the rest
//! of the kernel: no lock, no memory to look for, and no function, not even `memcpy`, that may be what is damaged. What can
//! still be damaged without a remedy is these few lines.

use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicPtr, AtomicU64, AtomicUsize, Ordering};

/// A section of the kernel, and its copies. They never move, and nobody writes them but [`Section::repair`].
struct Section {
    /// What runs, then the copies.
    three: [AtomicPtr<u64>; 3],
    words: AtomicUsize,
}

/// `.text`, then `.rodata`.
static SECTIONS: [Section; 2] = [const { Section { three: [const { AtomicPtr::new(core::ptr::null_mut()) }; 3], words: AtomicUsize::new(0) } }; 2];

/// Words that are compared at once by the clock.
const PAGE: usize = 512;

/// Starts to watch a section: `.text` is number 0 and `.rodata` number 1. `copy` is one of it, that stays where it is for good.
/// Without memory for the other copy, it is not watched.
///
/// # Safety
/// `live` is a resident section as long as `copy`, aligned on 8 bytes, and nobody has damaged it so far.
pub unsafe fn watch(number: usize, live: *mut u8, copy: &[u8]) {
    let section = &SECTIONS[number];
    let words = copy.len() / 8;
    let mut second: Vec<u64> = Vec::new();
    if section.words.load(Ordering::Acquire) != 0 || !copy.as_ptr().cast::<u64>().is_aligned() || second.try_reserve_exact(words).is_err() {
        return;
    }
    second.extend(copy.as_chunks::<8>().0.iter().map(|word| u64::from_ne_bytes(*word)));
    for (place, of) in section.three.iter().zip([live.cast(), copy.as_ptr().cast_mut().cast(), second.leak().as_mut_ptr()]) {
        place.store(of, Ordering::Relaxed);
    }
    section.words.store(words, Ordering::Release);
}

/// [`repair`], for whoever does not tell what was found: the next one does.
pub fn repair_quietly() {
    FOUND.fetch_add(repair().unwrap_or(0), Ordering::Relaxed);
}

/// What was found by [`repair_quietly`] since the last time.
pub fn found() -> usize {
    FOUND.swap(0, Ordering::Relaxed)
}

static FOUND: AtomicUsize = AtomicUsize::new(0);

/// Repairs all that is watched. Returns how many words of the code were wrong, `None` if there is one for which all three
/// say something else.
#[inline(never)]
pub fn repair() -> Option<usize> {
    let mut repaired = 0;
    let mut i = 0;
    while i < 2 {
        repaired += SECTIONS[i].repair()?;
        i += 1;
    }
    Some(repaired)
}

/// Compares some pages with one of their copies, the next ones each time, and repairs what differs: code that is damaged can
/// do harm for long before it brings a fault. For the clock of each processor.
pub fn look_at_some_pages() {
    const AT_ONCE: usize = 2;
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let pages = SECTIONS.each_ref().map(|section| section.words.load(Ordering::Acquire).div_ceil(PAGE));
    // Both copies in turn.
    let round = 2 * (pages[0] + pages[1]);
    if round == 0 {
        return;
    }
    #[cfg(target_os = "none")]
    look_at_a_hot_place();
    let mut at = NEXT.fetch_add(AT_ONCE, Ordering::Relaxed) % round;
    let copy = 1 + at / (round / 2);
    at %= round / 2;
    let (section, page) = if at < pages[0] { (&SECTIONS[0], at) } else { (&SECTIONS[1], at - pages[0]) };
    let end = ((page + AT_ONCE) * PAGE).min(section.words.load(Ordering::Acquire));
    if section.first_difference(copy, page * PAGE, end).is_some() {
        repair_and_tell();
    }
}

/// Where all processors go thousands of times each second: damage there does the most harm, and these pages are looked at a
/// hundred times each second instead of a few.
#[cfg(target_os = "none")]
fn hot_places() -> [u64; 11] {
    use crate::arch::x86_64::exceptions::{irq::do_irq_timer, page_fault::do_page_fault};
    use crate::arch::x86_64::{smp::kernel_lock::kernel_lock_enter, syscall::syscall_rust_handler};
    use crate::scheduler::core::switch;
    use crate::syscall::{dispatch::dispatch, validation::copy_to_user};
    extern "C" {
        fn exc_page_fault_handler();
        fn syscall_entry_asm();
        fn memcpy(to: *mut u8, from: *const u8, size: usize) -> *mut u8;
    }
    [
        exc_page_fault_handler as *const () as u64,
        syscall_entry_asm as *const () as u64,
        do_irq_timer as *const () as u64,
        do_page_fault as *const () as u64,
        kernel_lock_enter as *const () as u64,
        syscall_rust_handler as *const () as u64,
        dispatch as *const () as u64,
        switch::schedule_block as *const () as u64,
        switch::context_switch as *const () as u64,
        copy_to_user as *const () as u64,
        memcpy as *const () as u64,
    ]
}

/// Compares the page of one of them, and the one after it. For the clock of each processor.
#[cfg(target_os = "none")]
fn look_at_a_hot_place() {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let turn = NEXT.fetch_add(1, Ordering::Relaxed);
    let places = hot_places();
    let (code, copy) = (&SECTIONS[0], 1 + turn / places.len() % 2);
    let (start, words) = (code.three[0].load(Ordering::Relaxed) as u64, code.words.load(Ordering::Acquire));
    let page = (places[turn % places.len()].wrapping_sub(start) / 8) as usize / PAGE;
    if code.first_difference(copy, page * PAGE, ((page + 2) * PAGE).min(words)).is_some() {
        repair_and_tell();
    }
}

/// Something has failed that seldom does: a program has met a fault, or a system call says that the kernel could not do its
/// work. The code of the kernel may be what is damaged, and the next ones must not find it so: all of it is looked at, a few
/// times each second at most.
#[cold]
pub fn something_has_failed() {
    const PERIOD_NS: u64 = 200_000_000;
    static NEXT_NS: AtomicU64 = AtomicU64::new(0);
    let now = crate::scheduler::timer::monotonic_ns();
    if now >= NEXT_NS.load(Ordering::Relaxed) {
        NEXT_NS.store(now + PERIOD_NS, Ordering::Relaxed);
        if SECTIONS.iter().any(|section| section.first_difference(1, 0, section.words.load(Ordering::Acquire)).is_some()) {
            repair_and_tell();
        }
    }
}

/// Whether the code was damaged a short time ago: whoever was running it may be anywhere, and is not given much time.
pub fn was_damaged_lately() -> bool {
    const SHORT_NS: u64 = 3_000_000_000;
    let last = LAST_NS.load(Ordering::Relaxed);
    last != 0 && crate::scheduler::timer::monotonic_ns() < last + SHORT_NS
}

/// Whether damaged code has run since the last time that this was asked: what it has counted may be wrong.
pub fn take_suspicion() -> bool {
    IS_SUSPECT.swap(false, Ordering::AcqRel)
}

static IS_SUSPECT: AtomicBool = AtomicBool::new(false);
static LAST_NS: AtomicU64 = AtomicU64::new(0);

fn repair_and_tell() {
    let result = repair();
    LAST_NS.store(crate::scheduler::timer::monotonic_ns().max(1), Ordering::Relaxed);
    IS_SUSPECT.store(true, Ordering::Release);
    crate::arch::x86_64::terminal::debug_write("\n[ExoPhoenix] code noyau abîmé : ".as_bytes());
    crate::arch::x86_64::terminal::debug_write(match result {
        Some(0) => "seule une copie l'était, elle est refaite\n",
        Some(_) => "réparé avant toute faute\n",
        None => "irréparable\n",
    }.as_bytes());
}

impl Section {
    /// The first word from `from` on, before `end`, for which this copy differs from what runs.
    #[inline(always)]
    fn first_difference(&self, copy: usize, from: usize, end: usize) -> Option<usize> {
        let count = end.saturating_sub(from);
        if count == 0 {
            return None;
        }
        let (live, other) = (self.three[0].load(Ordering::Relaxed), self.three[copy].load(Ordering::Relaxed));
        let left: usize;
        let is_same: u8;
        // SAFETY: both have at least `end` words. Only reads them.
        unsafe {
            core::arch::asm!("repe cmpsq", "sete {is_same}", is_same = out(reg_byte) is_same, inout("rcx") count => left,
                inout("rsi") live.add(from) => _, inout("rdi") other.add(from) => _, options(nostack, readonly));
        }
        (is_same == 0).then(|| end - left - 1)
    }

    /// Makes the three the same again.
    #[inline(always)]
    fn repair(&self) -> Option<usize> {
        let words = self.words.load(Ordering::Acquire);
        let three = [self.three[0].load(Ordering::Relaxed), self.three[1].load(Ordering::Relaxed), self.three[2].load(Ordering::Relaxed)];
        let mut repaired = 0;
        let mut copy = 1;
        while copy < 3 {
            let mut from = 0;
            while let Some(at) = self.first_difference(copy, from, words) {
                // SAFETY: inside of the three. Whoever repairs the same word at the same time writes the same.
                unsafe {
                    let [live, a, b] = [three[0].add(at).read_volatile(), three[1].add(at).read_volatile(), three[2].add(at).read_volatile()];
                    if a == b {
                        write_protected(three[0].add(at), a);
                        repaired += 1;
                    } else if live == b {
                        three[1].add(at).write_volatile(live);
                    } else if live == a {
                        three[2].add(at).write_volatile(live);
                    } else {
                        return None;
                    }
                }
                from = at + 1;
            }
            copy += 1;
        }
        Some(repaired)
    }
}

/// Writes a word of a section that nobody may write.
///
/// # Safety
/// `at` is a word of the code of the kernel, and `word` what it should be.
#[inline(always)]
unsafe fn write_protected(at: *mut u64, word: u64) {
    // SAFETY: caller's contract. Ring 0. The protection of read-only pages (`CR0.WP`) is off for one instruction, during which
    // nothing can interrupt it but an NMI, that writes no code either. The one of return addresses (`CR4.CET`) does not go
    // without it, and nothing returns meanwhile. `cpuid` makes the processor forget what it has read of the code.
    #[cfg(target_os = "none")]
    unsafe {
        core::arch::asm!(
            "pushfq", "cli",
            "mov {cr4}, cr4", "mov {off}, {cr4}", "btr {off}, 23", "mov cr4, {off}",
            "mov {cr0}, cr0", "mov {off}, {cr0}", "btr {off}, 16", "mov cr0, {off}",
            "mov [{at}], {word}",
            "mov cr0, {cr0}", "mov cr4, {cr4}",
            "mov {off}, rbx", "xor eax, eax", "cpuid", "mov rbx, {off}",
            "popfq",
            cr0 = out(reg) _, cr4 = out(reg) _, off = out(reg) _, at = in(reg) at, word = in(reg) word,
            out("rax") _, out("rcx") _, out("rdx") _,
        );
    }
    // SAFETY: caller's contract. No protection in the tests.
    #[cfg(not(target_os = "none"))]
    unsafe {
        at.write_volatile(word);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WORDS: usize = 2 * PAGE + 5;

    fn section(three: &mut [Vec<u64>; 3]) -> Section {
        Section { three: three.each_mut().map(|of| AtomicPtr::new(of.as_mut_ptr())), words: AtomicUsize::new(WORDS) }
    }

    fn clean() -> Vec<u64> {
        (0..WORDS as u64).map(|i| i * 0x0101_0101).collect()
    }

    #[test]
    fn what_two_of_three_say_is_right() {
        // Which words of what runs and of the copies are damaged, and how many are repaired in what runs.
        let cases: [([&[usize]; 3], Option<usize>); 8] = [
            ([&[], &[], &[]], Some(0)),
            ([&[3], &[], &[]], Some(1)),
            ([&[0, 1, WORDS - 1], &[], &[]], Some(3)),
            ([&[], &[7], &[]], Some(0)),
            ([&[], &[], &[WORDS - 1]], Some(0)),
            ([&[3], &[4], &[5, 600]], Some(1)),
            // Two that are damaged at the same place, each in its own way.
            ([&[3], &[3], &[]], None),
            ([&[], &[3], &[3]], None),
        ];
        for (damaged, expected) in cases {
            let mut three = [clean(), clean(), clean()];
            for (i, words) in damaged.iter().enumerate() {
                words.iter().for_each(|&at| three[i][at] ^= 1 << (i * 9));
            }
            assert_eq!(section(&mut three).repair(), expected, "{damaged:?}");
            if expected.is_some() {
                assert!(three.iter().all(|of| *of == clean()), "{damaged:?}");
            }
        }
    }

    #[test]
    fn the_first_difference_is_found_and_only_there() {
        let mut three = [clean(), clean(), clean()];
        three[1][700] ^= 1;
        let section = section(&mut three);
        let found = [(0, WORDS), (700, 701), (0, 700), (701, WORDS), (5, 5)].map(|(from, end)| section.first_difference(1, from, end));
        assert_eq!(found, [Some(700), Some(700), None, None, None]);
        assert_eq!(section.first_difference(2, 0, WORDS), None);
    }
}
