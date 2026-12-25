//! The side of the server of the links: see `exo_wire::link`. It lends the free room of a connection to the kernel, and
//! keeps the counters of the TCP stack and those of the link together.

use exo_syscall_abi::link::{Buffers, Link};
use smoltcp::socket::tcp;

/// The queues of a connection. Each function gives its bytes in one piece, that ends where the memory of the queue
/// ends, and says how many of them it has added or freed. `None`: this side of the connection is over.
pub trait Queues {
    fn add<R>(&mut self, f: impl FnOnce(&mut [u8]) -> (usize, R)) -> Option<R>;
    fn free<R>(&mut self, f: impl FnOnce(&mut [u8]) -> (usize, R)) -> Option<R>;
    fn received(&self) -> usize;
}

impl Queues for tcp::Socket<'_> {
    fn add<R>(&mut self, f: impl FnOnce(&mut [u8]) -> (usize, R)) -> Option<R> {
        self.send(f).ok()
    }
    fn free<R>(&mut self, f: impl FnOnce(&mut [u8]) -> (usize, R)) -> Option<R> {
        self.recv(f).ok()
    }
    fn received(&self) -> usize {
        self.recv_queue()
    }
}

/// The counters do not fit: the connection has to end, its bytes would not be the right ones.
#[derive(Debug, PartialEq, Eq)]
pub struct Broken;

/// Memory of the two queues of a connection.
#[derive(Clone, Copy)]
pub struct Memory {
    pub buffers: Buffers,
    pub rx: *mut u8,
    pub tx: *mut u8,
}

/// What the server knows of a link.
#[derive(Clone, Copy)]
pub struct Side {
    pub handle: u32,
    has_grant: bool,
    /// Where the grant starts, and how much of it the TCP stack already has.
    at: usize,
    done: usize,
    /// Pages at the start of the memory to send that exist: the kernel does not make them. A queue only goes forward
    /// in its memory, or back to its start, so that they are all there before its next free byte.
    pages: usize,
}

const PAGE: usize = 4096;
/// Lent at once. More would only take memory: it is lent again before the kernel needs it.
const MOST_LENT: usize = 64 * 1024;

impl Side {
    pub const fn new() -> Self {
        Self { handle: 0, has_grant: false, at: 0, done: 0, pages: 0 }
    }

    pub const fn is_open(&self) -> bool {
        self.handle != 0
    }

    /// Opens the link of `handle`. `false` if the connection is not in a state for this, or if the kernel still uses
    /// the memory.
    pub fn open(&mut self, link: &Link, handle: u32, queues: &mut impl Queues, memory: Memory) -> bool {
        if link.is_busy() {
            return false;
        }
        let Some(start) = queues.free(|bytes| (0, bytes.as_ptr() as usize - memory.rx as usize)) else {
            return false;
        };
        link.open(handle, &memory.buffers, start % memory.buffers.rx_size);
        // Maybe another memory than before.
        (self.handle, self.has_grant, self.pages) = (handle, false, 0);
        true
    }

    /// The kernel starts nothing new. Bytes that it has given before are not lost: call [`Self::settle`] first.
    pub fn close(&mut self, link: &Link) {
        if self.is_open() {
            link.close();
            link.take_back();
            (self.handle, self.has_grant) = (0, false);
        }
    }

    /// Gives to the TCP stack what programs have written, frees what they have read, and lends the room there is.
    /// `true` if there is something to send.
    pub fn settle(&mut self, link: &Link, queues: &mut impl Queues, memory: Memory) -> Result<bool, Broken> {
        self.settle_received(link, queues, memory)?;
        let has_sent = self.settle_sent(link, queues, memory)?;
        self.lend(link, queues, memory);
        Ok(has_sent)
    }

    fn settle_received(&mut self, link: &Link, queues: &mut impl Queues, memory: Memory) -> Result<(), Broken> {
        let mut left = link.just_read(queues.received());
        while left != 0 {
            let start = link.rx_start(memory.buffers.rx_size);
            let freed = queues.free(|bytes| {
                let is_there = bytes.as_ptr() as usize == memory.rx as usize + start;
                let size = if is_there { left.min(bytes.len()) } else { 0 };
                (size, size)
            });
            let size = freed.filter(|&size| size != 0).ok_or(Broken)?;
            link.free(size);
            left -= size;
        }
        Ok(())
    }

    fn settle_sent(&mut self, link: &Link, queues: &mut impl Queues, memory: Memory) -> Result<bool, Broken> {
        if !self.has_grant {
            return Ok(false);
        }
        let next = self.at + self.done;
        let Some(free) = queues.add(|free| (0, free.as_ptr() as usize - memory.tx as usize)) else {
            // Nothing more can be sent. What the kernel adds from now on is refused.
            link.take_back();
            self.has_grant = false;
            return Ok(false);
        };
        if free == next {
            // The bytes are already where the TCP stack wants them.
            let new = (link.written() as usize).checked_sub(self.done).ok_or(Broken)?;
            let added = queues.add(|free| if new <= free.len() { (new, true) } else { (0, false) });
            self.done += new;
            return if added == Some(true) { Ok(new != 0) } else { Err(Broken) };
        }
        // An empty queue starts again from the beginning of its memory, and one that has reached the end too.
        let written = link.take_back() as usize;
        self.has_grant = false;
        let new = written.checked_sub(self.done).ok_or(Broken)?;
        let mut moved = 0;
        while moved < new {
            let size = queues.add(|free| {
                let size = (new - moved).min(free.len());
                // SAFETY: both places are in the memory to send of this connection, which outlives this. The kernel
                // no longer writes there, or only after these bytes.
                unsafe { core::ptr::copy(memory.tx.add(next + moved), free.as_mut_ptr(), size) };
                (size, size)
            });
            moved += size.filter(|&size| size != 0).ok_or(Broken)?;
        }
        Ok(new != 0)
    }

    fn lend(&mut self, link: &Link, queues: &mut impl Queues, memory: Memory) {
        let Some((at, size)) = queues.add(|free| (0, (free.as_ptr() as usize - memory.tx as usize, free.len()))) else {
            return;
        };
        let size = size.min(MOST_LENT);
        if size == 0 {
            return;
        }
        let end = (at + size).div_ceil(PAGE);
        for page in self.pages.max(at / PAGE)..end {
            // SAFETY: a free byte of the memory to send, that the kernel does not use yet.
            unsafe { memory.tx.add(at.max(page * PAGE)).write_volatile(0) };
        }
        self.pages = self.pages.max(end);
        if self.has_grant {
            link.extend(self.done + size);
        } else {
            link.grant(at, size);
            (self.has_grant, self.at, self.done) = (true, at, 0);
        }
    }
}

impl Default for Side {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use exo_syscall_abi::link::{LARGE_LINKS, LINKS, RX_MEMORY, TX_MEMORY};
    use smoltcp::storage::RingBuffer;
    use std::boxed::Box;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::vec::Vec;
    use std::{thread, vec};

    /// The very queues of `smoltcp`, without TCP.
    struct Model {
        rx: RingBuffer<'static, u8>,
        tx: RingBuffer<'static, u8>,
    }

    impl Model {
        /// As TCP does: an empty queue goes on from where it was.
        fn receive(&mut self, bytes: &[u8]) -> usize {
            let size = self.rx.write_unallocated(0, bytes);
            self.rx.enqueue_unallocated(size);
            size
        }
    }

    impl Queues for Model {
        fn add<R>(&mut self, f: impl FnOnce(&mut [u8]) -> (usize, R)) -> Option<R> {
            Some(self.tx.enqueue_many_with(f).1)
        }
        fn free<R>(&mut self, f: impl FnOnce(&mut [u8]) -> (usize, R)) -> Option<R> {
            Some(self.rx.dequeue_many_with(f).1)
        }
        fn received(&self) -> usize {
            self.rx.len()
        }
    }

    struct Random(u64);

    impl Random {
        fn below(&mut self, end: usize) -> usize {
            self.0 = self.0.wrapping_mul(0xD1B5_4A32_D192_ED03).wrapping_add(0x9E37_79B9).rotate_left(23);
            (self.0 >> 20) as usize % end
        }
    }

    /// The memory of all the connections, that of one of them, and where the kernel sees it all.
    fn new_memory(buffers: Buffers) -> (Memory, [usize; 2]) {
        let [rx, tx] = [RX_MEMORY, TX_MEMORY].map(|size| vec![0u8; size].leak().as_mut_ptr());
        // SAFETY: inside.
        (unsafe { Memory { buffers, rx: rx.add(buffers.rx_at), tx: tx.add(buffers.tx_at) } }, [rx as usize, tx as usize])
    }

    fn model(memory: Memory) -> Model {
        // SAFETY: leaked, and only used through raw pointers elsewhere.
        let [rx, tx] = unsafe {
            [(memory.rx, memory.buffers.rx_size), (memory.tx, memory.buffers.tx_size)]
                .map(|(start, size)| &mut *core::ptr::slice_from_raw_parts_mut(start, size))
        };
        Model { rx: RingBuffer::new(rx), tx: RingBuffer::new(tx) }
    }

    /// Byte number `i` of a stream: a byte that is lost, moved or sent twice shows at once.
    fn byte(i: usize) -> u8 {
        (i as u32).wrapping_mul(0x9E37_79B1).to_be_bytes()[0]
    }

    /// What the kernel does with a link, in another thread: `total` bytes each way.
    fn kernel(link: &Link, handle: u32, memory: [usize; 2], total: usize, seed: u64) {
        let (mut random, mut sent, mut read) = (Random(seed), 0, 0);
        while sent < total || read < total {
            assert!(link.enter(handle));
            if let Some(room) = link.room().filter(|room| room.size != 0 && sent < total) {
                let most = if random.below(4) == 0 { 70_000 } else { 900 };
                let size = (1 + random.below(most)).min(room.size).min(total - sent);
                for i in 0..size {
                    // SAFETY: lent by the server.
                    unsafe { ((memory[1] + room.at + i) as *mut u8).write(byte(sent + i)) };
                }
                // Taken back meanwhile: written again elsewhere.
                if link.give(room, size) {
                    sent += size;
                }
            }
            let (at, waiting) = link.received().unwrap();
            let size = waiting.min(1 + random.below(50_000));
            for i in 0..size {
                // SAFETY: these bytes are for the kernel until `take`.
                assert_eq!(unsafe { ((memory[0] + at + i) as *const u8).read() }, byte(read + i), "byte {}", read + i);
            }
            link.take(size);
            read += size;
            link.leave();
            if random.below(8) == 0 {
                thread::yield_now();
            }
        }
    }

    /// The kernel and the server at full speed, each in its own thread, with queues that fill, empty, and turn. Every
    /// byte arrives once, in order, both ways.
    #[test]
    fn no_byte_is_lost_or_moved_between_two_processors() {
        both_ways(Buffers::usual(3), 24 << 20);
        both_ways(Buffers::large(LARGE_LINKS - 1), 48 << 20);
    }

    fn both_ways(buffers: Buffers, total: usize) {
        let link: &'static Link = Box::leak(Box::default());
        let (memory, places) = new_memory(buffers);
        link.take_back();
        let (mut queues, mut side, mut random) = (model(memory), Side::new(), Random(7));
        assert!(side.open(link, 5, &mut queues, memory));
        let other = thread::spawn(move || kernel(link, 5, places, total, 11));
        let (mut left, mut came) = (0, 0);
        while left < total || !other.is_finished() {
            side.settle(link, &mut queues, memory).unwrap();
            // The peer acknowledges what it wants, often everything.
            let acknowledged = if random.below(3) == 0 { queues.tx.len() } else { random.below(queues.tx.len() + 1) };
            let mut got = 0;
            while got < acknowledged {
                got += queues.tx.dequeue_many_with(|bytes| {
                    let size = bytes.len().min(acknowledged - got);
                    assert!(bytes[..size].iter().enumerate().all(|(i, &b)| b == byte(left + got + i)), "after {left}");
                    (size, ())
                }).0;
            }
            left += got;
            // And sends what fits.
            let size = random.below(60_000).min(total - came);
            let bytes: Vec<u8> = (0..size).map(|i| byte(came + i)).collect();
            came += queues.receive(&bytes);
            link.set_received(queues.received());
        }
        other.join().unwrap();
        assert_eq!((left, came), (total, total));
        side.settle(link, &mut queues, memory).unwrap();
        assert_eq!(queues.received(), 0);
    }

    /// The memory goes from one connection to the next while the kernel never stops reading: it never gets a byte of
    /// a connection that is not the one that it has entered.
    #[test]
    fn a_reader_never_sees_the_bytes_of_the_next_connection() {
        let link: &'static Link = Box::leak(Box::default());
        let (memory, [rx, _]) = new_memory(Buffers::usual(LINKS - 1));
        link.take_back();
        static NOW: AtomicUsize = AtomicUsize::new(0);
        static OVER: AtomicBool = AtomicBool::new(false);
        let reader = thread::spawn(move || {
            let mut seen = 0;
            while !OVER.load(Ordering::Relaxed) {
                let handle = NOW.load(Ordering::Relaxed) as u32;
                if !link.enter(handle) {
                    continue;
                }
                let (at, size) = link.received().unwrap();
                for i in 0..size.min(3000) {
                    // SAFETY: the kernel has entered: this memory stays that of `handle`.
                    assert_eq!(unsafe { ((rx + at + i) as *const u8).read_volatile() }, handle as u8);
                }
                seen += usize::from(size != 0);
                link.leave();
            }
            seen
        });
        let mut side = Side::new();
        let (mut handle, mut kept) = (1, 0);
        while handle < 60_000 {
            let mut queues = model(memory);
            if !side.open(link, handle, &mut queues, memory) {
                kept += 1;
                continue;
            }
            queues.receive(&[handle as u8; 3000]);
            link.set_received(3000);
            NOW.store(handle as usize, Ordering::Relaxed);
            if handle % 16 == 0 {
                thread::yield_now();
            }
            side.close(link);
            handle += 1;
            // What `take_free_slot` does.
            while link.is_busy() {
                kept += 1;
                std::hint::spin_loop();
            }
        }
        OVER.store(true, Ordering::Relaxed);
        assert!(reader.join().unwrap() > 0);
        std::println!("the memory was kept {kept} times");
    }

    #[test]
    fn numbers_that_make_no_sense_end_the_connection() {
        let (link, (memory, _)) = (Link::default(), new_memory(Buffers::usual(0)));
        link.take_back();
        let (mut queues, mut side) = (model(memory), Side::new());
        assert!(side.open(&link, 9, &mut queues, memory));
        side.settle(&link, &mut queues, memory).unwrap();
        // More read than there was: only what was there is freed.
        queues.receive(&[1; 100]);
        link.set_received(100);
        link.take(5000);
        side.settle(&link, &mut queues, memory).unwrap();
        assert_eq!(queues.received(), 0);
        // A closed link takes nothing more, and the kernel is told.
        let room = link.room().unwrap();
        side.close(&link);
        assert!(!link.give(room, 10) && link.room().is_none() && !link.enter(9) && !link.enter(0));
        assert!(!link.is_busy());
    }
}
