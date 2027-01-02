//! Bytes that wait, in the order in which they came.
//!
//! A fault of the kernel may stop a change anywhere (`exophoenix/recovery.rs`): bytes come in, or go out, by one single write, once
//! all that it needs is ready. Whoever knows where the ring was before knows then whether they have moved.

use alloc::boxed::Box;
use alloc::vec::Vec;
use core::mem::MaybeUninit;
use core::sync::atomic::{compiler_fence, AtomicU64, Ordering};

#[derive(Default)]
pub(super) struct Ring {
    /// As many bytes as a power of two, or none. One word, that a single write changes. Only those that wait were ever written.
    room: Option<Box<Vec<MaybeUninit<u8>>>>,
    /// How many bytes have gone out since the beginning, and how many have come in: where they are is the rest of a division.
    out: AtomicU64,
    come: AtomicU64,
}

impl Ring {
    pub fn len(&self) -> usize {
        (self.come() - self.out()) as usize
    }

    pub fn out(&self) -> u64 {
        self.out.load(Ordering::Acquire)
    }

    pub fn come(&self) -> u64 {
        self.come.load(Ordering::Acquire)
    }

    pub fn capacity(&self) -> usize {
        self.room.as_ref().map_or(0, |room| room.len())
    }

    /// Makes room for `more` bytes. `false`: there is no memory, and nothing has changed.
    pub fn make_room(&mut self, more: usize) -> bool {
        const LEAST: usize = 64;
        let Some(needed) = self.len().checked_add(more) else { return false };
        if needed <= self.capacity() {
            return true;
        }
        let Some(size) = needed.max(LEAST).checked_next_power_of_two() else { return false };
        let mut room = Vec::new();
        if room.try_reserve_exact(size).is_err() {
            return false;
        }
        // SAFETY: as much was reserved, and nothing is said of what is there.
        unsafe { room.set_len(size) };
        let [first, second] = self.next(usize::MAX);
        let at = self.out();
        put(&mut room, at, first);
        put(&mut room, at + first.len() as u64, second);
        self.room = Some(Box::new(room));
        true
    }

    /// Adds these bytes, for which there is room.
    pub fn push(&mut self, bytes: &[u8]) {
        assert!(self.len() + bytes.len() <= self.capacity(), "no room was made");
        let come = self.come();
        if let Some(room) = &mut self.room {
            put(room, come, bytes);
        }
        compiler_fence(Ordering::SeqCst);
        self.come.store(come + bytes.len() as u64, Ordering::Release);
        compiler_fence(Ordering::SeqCst);
    }

    /// The next bytes, `most` at most, in two pieces.
    pub fn next(&self, most: usize) -> [&[u8]; 2] {
        let Some(room) = &self.room else { return [&[]; 2] };
        let (start, size) = (place(room, self.out()), most.min(self.len()));
        let in_first = size.min(room.len() - start);
        // SAFETY: all those that wait were written by `put`.
        [&room[start..start + in_first], &room[..size - in_first]].map(|part| unsafe { &*(core::ptr::from_ref(part) as *const [u8]) })
    }

    /// The next `count` bytes leave. An empty ring gives back what is above `kept` bytes.
    pub fn take(&mut self, count: usize, kept: usize) {
        let count = count.min(self.len()) as u64;
        self.out.store(self.out() + count, Ordering::Release);
        compiler_fence(Ordering::SeqCst);
        if self.len() == 0 && self.capacity() > kept {
            self.room = None;
        }
    }
}

fn place(room: &[MaybeUninit<u8>], at: u64) -> usize {
    at as usize & (room.len() - 1)
}

fn put(room: &mut [MaybeUninit<u8>], at: u64, bytes: &[u8]) {
    let start = place(room, at);
    let (first, second) = bytes.split_at(bytes.len().min(room.len() - start));
    let to = &mut room[start..start + first.len()];
    // SAFETY: as many bytes in both, and the ring is nobody else's.
    unsafe { core::ptr::copy_nonoverlapping(first.as_ptr(), to.as_mut_ptr().cast(), first.len()) };
    let to = &mut room[..second.len()];
    // SAFETY: as above.
    unsafe { core::ptr::copy_nonoverlapping(second.as_ptr(), to.as_mut_ptr().cast(), second.len()) };
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::collections::VecDeque;

    #[test]
    fn bytes_come_out_in_their_order() {
        let (mut ring, mut model, mut random, mut next) = (Ring::default(), VecDeque::new(), 0x9E37_79B9_7F4A_7C15u64, 0u8);
        for round in 0..20_000 {
            random = random.wrapping_mul(0xD1B5_4A32_D192_ED03).rotate_left(23);
            let count = (random >> 24) as usize % if round % 100 == 0 { 3000 } else { 200 };
            if random & 1 == 0 {
                let bytes: Vec<u8> = (0..count).map(|_| { next = next.wrapping_add(1); next }).collect();
                assert!(ring.make_room(count) && ring.capacity().is_power_of_two() | (count == 0));
                let before = ring.come();
                ring.push(&bytes);
                assert_eq!(ring.come() - before, count as u64);
                model.extend(bytes);
            } else {
                let expected: Vec<u8> = model.iter().copied().take(count).collect();
                assert_eq!(ring.next(count).concat(), expected);
                ring.take(count, 1024);
                model.drain(..expected.len());
            }
            assert_eq!(ring.len(), model.len());
            assert!(ring.len() != 0 || ring.capacity() <= 1024 || random & 1 == 0);
        }
        assert!(!ring.make_room(usize::MAX) && ring.next(usize::MAX).concat() == model.make_contiguous());
    }

    /// What is told of the bytes changes in one word, whatever was copied before it.
    #[test]
    fn bytes_that_are_not_told_are_not_there() {
        let mut ring = Ring::default();
        assert!(ring.make_room(100) && ring.next(9).concat().is_empty());
        ring.push(b"hello");
        // The copy is made, and a fault comes before the word that tells it.
        let come = ring.come();
        put(ring.room.as_mut().unwrap(), come, b" world");
        assert_eq!((ring.len(), ring.next(100).concat()), (5, b"hello".to_vec()));
        ring.push(b", you");
        assert_eq!(ring.next(100).concat(), b"hello, you");
    }
}
