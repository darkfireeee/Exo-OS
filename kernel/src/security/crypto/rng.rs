//! The only random generator of the kernel.
//!
//! What goes in: the generator of the processor (RDSEED, then RDRAND), the 64 bytes that exo-boot has collected, what
//! programs write to `/dev/urandom` (`init` gives back what it has kept from the last start), and the time that small
//! pieces of work take. Each one is mixed into the key with BLAKE3: a bad source never makes the others worse.
//!
//! What comes out is ChaCha20. Each time that it runs, the first bytes replace the key, and the others are erased once
//! given: whoever reads the memory of the kernel learns nothing about the numbers that were given before.
//!
//! Not for the NMI handlers: there is a lock.

use super::blake3::Blake3Hasher;
use crate::arch::x86_64::cpu::features::cpu_features_or_none;
use core::sync::atomic::{compiler_fence, Ordering};
use exo_fscrypt::chacha20_xor;
use spin::Mutex;

const BLOCK: usize = 64;
const BLOCKS: usize = 8;
const KEY: usize = 32;
const STOCK: usize = BLOCKS * BLOCK - KEY;
/// The sources are asked again after this many times that ChaCha20 has run: 240 KiB.
const RUNS_BEFORE_SOURCES: u32 = 512;
/// Pieces of work whose time is measured on a machine without any generator, and how many must be uneven.
const TIMED: u32 = 2048;
const UNEVEN_ENOUGH: u32 = 512;

/// Not elided: the bytes are never read again.
fn erase(bytes: &mut [u8]) {
    for byte in bytes {
        // SAFETY: a valid reference.
        unsafe { core::ptr::write_volatile(byte, 0) };
    }
    compiler_fence(Ordering::SeqCst);
}

struct Generator {
    key: [u8; KEY],
    /// Bytes not given yet: the last `left` ones. Those before are erased.
    stock: [u8; STOCK],
    left: usize,
    runs: u32,
    is_started: bool,
    has_hardware: bool,
}

impl Generator {
    const fn new() -> Self {
        Self { key: [0; KEY], stock: [0; STOCK], left: 0, runs: 0, is_started: false, has_hardware: false }
    }

    fn mix(&mut self, input: &[u8]) {
        let mut hasher = Blake3Hasher::new_keyed(&self.key);
        hasher.update(input);
        hasher.finalize(&mut self.key);
        erase(&mut self.stock);
        self.left = 0;
    }

    fn run(&mut self) {
        let mut bytes = [0u8; BLOCKS * BLOCK];
        chacha20_xor(&self.key, &mut bytes);
        self.key.copy_from_slice(&bytes[..KEY]);
        self.stock.copy_from_slice(&bytes[KEY..]);
        erase(&mut bytes);
        self.left = STOCK;
        self.runs += 1;
    }

    fn give(&mut self, mut out: &mut [u8]) {
        while !out.is_empty() {
            if self.left == 0 {
                self.run();
            }
            let size = out.len().min(self.left);
            let given = &mut self.stock[STOCK - self.left..][..size];
            let (now, later) = out.split_at_mut(size);
            now.copy_from_slice(given);
            erase(given);
            self.left -= size;
            out = later;
        }
    }

    fn ask_sources(&mut self) {
        let hardware = [rdseed64 as fn() -> Option<u64>, rdrand64].map(from_hardware);
        for values in hardware.iter().flatten() {
            self.mix(values.map(u64::to_le_bytes).as_flattened());
            self.has_hardware = true;
        }
        let stack = crate::arch::x86_64::read_rsp();
        self.mix([read_tsc(), stack].map(u64::to_le_bytes).as_flattened());
        if !self.has_hardware && !self.is_started {
            // An even clock gives little each time.
            let mut uneven = 0;
            for _ in 0..8 {
                let (mut digest, more) = from_time(read_tsc);
                self.mix(&digest);
                erase(&mut digest);
                uneven += more;
                if uneven >= UNEVEN_ENOUGH {
                    break;
                }
            }
        }
        self.runs = 0;
        self.is_started = true;
    }

    fn fill(&mut self, out: &mut [u8]) {
        if !self.is_started || self.runs >= RUNS_BEFORE_SOURCES {
            self.ask_sources();
        }
        self.give(out);
    }
}

/// Four numbers of the processor. `None` if it has no such generator, or a broken one: some always answer the same after
/// they have slept.
fn from_hardware(read: impl Fn() -> Option<u64>) -> Option<[u64; 4]> {
    let mut values = [0; 4];
    for value in &mut values {
        // Too many programs may ask it at the same time.
        *value = (0..64).find_map(|_| read().or_else(|| { crate::arch::x86_64::cpu_pause(); None }))?;
    }
    values.windows(2).all(|pair| pair[0] != pair[1]).then_some(values)
}

/// Times small pieces of work, whose size depends on those before. Returns what comes out of all of them, and how many
/// took a time that the last ones did not tell.
fn from_time(clock: impl Fn() -> u64) -> ([u8; KEY], u32) {
    let mut digest = [0u8; KEY];
    let (mut before, mut steps, mut uneven) = (clock(), [0u64; 2], 0);
    for _ in 0..TIMED {
        let mut hasher = Blake3Hasher::new_keyed(&digest);
        for _ in 0..1 + digest[0] % 8 {
            hasher.update(&digest);
        }
        let now = clock();
        hasher.update(&now.to_le_bytes());
        hasher.finalize(&mut digest);
        let step = now.wrapping_sub(before);
        let change = step.wrapping_sub(steps[0]);
        uneven += u32::from(step != 0 && change != 0 && change != steps[1]);
        steps = [step, change];
        before = now;
    }
    (digest, uneven)
}

fn rdrand64() -> Option<u64> {
    if !cpu_features_or_none().is_some_and(|features| features.has_rdrand()) {
        return None;
    }
    // SAFETY: the processor has the instruction.
    unsafe { crate::arch::x86_64::rdrand64_once() }
}

fn rdseed64() -> Option<u64> {
    if !cpu_features_or_none().is_some_and(|features| features.has_rdseed()) {
        return None;
    }
    // SAFETY: the processor has the instruction.
    unsafe { crate::arch::x86_64::rdseed64_once() }
}

fn read_tsc() -> u64 {
    crate::arch::x86_64::cpu::tsc::read_tsc()
}

static GENERATOR: Mutex<Generator> = Mutex::new(Generator::new());

/// Fills `out` with numbers that nobody can guess. Never fails: the first call starts the generator.
pub fn rng_fill(out: &mut [u8]) {
    GENERATOR.lock().fill(out);
}

pub fn rng_u64() -> u64 {
    let mut bytes = [0; 8];
    rng_fill(&mut bytes);
    u64::from_le_bytes(bytes)
}

/// Mixes in what someone else has collected. It never makes the numbers easier to guess, whoever has chosen it.
pub fn rng_mix(input: &[u8]) {
    GENERATOR.lock().mix(input);
}

/// Whether the processor has a random generator that works. Without one, a key that lasts is not made.
pub fn rng_hw_seeded() -> bool {
    let mut generator = GENERATOR.lock();
    if !generator.is_started {
        generator.ask_sources();
    }
    generator.has_hardware
}

/// For whoever may not wait for the lock. `false` if someone else has it: `out` is left as it is.
pub fn rng_try_fill(out: &mut [u8]) -> bool {
    let generator = GENERATOR.try_lock();
    generator.map(|mut generator| generator.fill(out)).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::cell::Cell;

    fn started(key: u8) -> Generator {
        Generator { key: [key; KEY], is_started: true, ..Generator::new() }
    }

    fn numbers(generator: &mut Generator, size: usize) -> alloc::vec::Vec<u8> {
        let mut out = alloc::vec![0; size];
        generator.fill(&mut out);
        out
    }

    fn holds(memory: &[u8], number: &[u8]) -> bool {
        memory.windows(number.len()).any(|part| part == number)
    }

    #[test]
    fn numbers_do_not_come_twice() {
        let mut all = [[0u8; 32]; 64];
        all.iter_mut().for_each(|out| rng_fill(out));
        for (i, one) in all.iter().enumerate() {
            assert!(!all[..i].contains(one) && *one != [0; 32]);
        }
    }

    /// An attacker who reads the whole state after a key was drawn does not find it again.
    #[test]
    fn the_state_does_not_tell_what_was_given() {
        for before in [0, 5, STOCK - 20, STOCK, 3 * STOCK + 7] {
            let mut generator = started(7);
            numbers(&mut generator, before);
            let secret = numbers(&mut generator, 32);
            // Those of the next run cannot come from its key either.
            let Generator { key, stock, .. } = &generator;
            assert!(!holds(stock, &secret[..8]) && !holds(stock, &secret[24..]) && !holds(key, &secret[..8]));
            let mut later = Generator { key: *key, ..started(0) };
            assert!(!holds(&numbers(&mut later, 64 * STOCK), &secret[..8]));
        }
    }

    #[test]
    fn what_is_mixed_in_changes_all_that_follows() {
        let [mut same, mut other, mut third] = [1, 1, 1].map(started);
        [&mut same, &mut other, &mut third].into_iter().for_each(|generator| assert_eq!(numbers(generator, 100), numbers(&mut started(1), 100)));
        other.mix(b"a");
        third.mix(b"b");
        let [same, other, third] = [&mut same, &mut other, &mut third].map(|generator| numbers(generator, 64));
        assert!(same != other && other != third && same != third);
    }

    /// What someone chooses does not let him choose the numbers: the key still counts.
    #[test]
    fn what_an_attacker_mixes_in_does_not_tell_the_numbers() {
        let [mut one, mut other] = [1, 2].map(started);
        [&mut one, &mut other].into_iter().for_each(|generator| generator.mix(&[0; 64]));
        assert_ne!(numbers(&mut one, 32), numbers(&mut other, 32));
    }

    #[test]
    fn a_broken_processor_is_not_believed() {
        assert_eq!(from_hardware(|| None), None);
        assert_eq!(from_hardware(|| Some(u64::MAX)), None);
        assert_eq!(from_hardware(|| Some(0)), None);
        let next = Cell::new(0);
        // Busy half of the time.
        let read = || { next.set(next.get() + 1); (next.get() % 2 == 0).then_some(next.get()) };
        assert_eq!(from_hardware(read), Some([2, 4, 6, 8]));
    }

    #[test]
    fn an_even_clock_counts_for_nothing() {
        for step in [0, 1, 1000] {
            let now = Cell::new(0);
            let (_, uneven) = from_time(|| { now.set(now.get() + step); now.get() });
            assert!(uneven <= 2, "{step}: {uneven}");
        }
        assert!(from_time(read_tsc).1 > 0);
    }

    #[test]
    fn the_sources_are_asked_again() {
        let mut generator = started(3);
        let expected = numbers(&mut started(3), STOCK * 4);
        numbers(&mut generator, STOCK * RUNS_BEFORE_SOURCES as usize);
        assert_eq!(generator.runs, RUNS_BEFORE_SOURCES);
        let key = generator.key;
        numbers(&mut generator, 1);
        assert_eq!(generator.runs, 1);
        assert_ne!(numbers(&mut generator, 64), numbers(&mut Generator { key, ..started(0) }, 64));
        assert_eq!(numbers(&mut started(3), STOCK * 4), expected);
    }
}
