//! The bytes of the TCP connections, shared by the kernel and `network_server` without any message.
//!
//! The buffers of a connection are in the memory of the server. The kernel copies the bytes of a program straight
//! into the one that sends, and those that have come straight out of the other one. Both sides only exchange
//! counters, in a [`Link`]. No program ever sees this memory.
//!
//! - **To receive**, the server says how many bytes have come since the start (`rx_ready`), and the kernel how many it
//!   has read (`rx_read`): a byte is always at its number modulo the size of the buffer.
//! - **To send**, the server lends a piece of its buffer: a grant. The kernel fills it from its start, and adds to the
//!   count. The server takes a grant back in one operation, after which the kernel can add nothing to it.
//!
//! The kernel trusts nothing that it reads here: a wrong number only harms the connections of the server.

use core::sync::atomic::{fence, AtomicU32, AtomicU64, Ordering};

/// Connections that can have a link.
pub const LINKS: usize = 97;
/// Buffers of a connection: what can be on its way at a time, 13 MB/s with a computer 20 ms away. Pages never used
/// take no memory.
pub const RX_SIZE: usize = 256 * 1024;
pub const TX_SIZE: usize = 256 * 1024;
/// Those of the first [`LARGE_LINKS`] connections with other computers: 200 and 100 MB/s at 20 ms.
pub const LARGE_LINKS: usize = 8;
pub const LARGE_RX_SIZE: usize = 4 * 1024 * 1024;
pub const LARGE_TX_SIZE: usize = 2 * 1024 * 1024;
const _: () = assert!(RX_SIZE.is_power_of_two() && LARGE_RX_SIZE.is_power_of_two());
/// Memory of all the buffers.
pub const RX_MEMORY: usize = LINKS * RX_SIZE + LARGE_LINKS * LARGE_RX_SIZE;
pub const TX_MEMORY: usize = LINKS * TX_SIZE + LARGE_LINKS * LARGE_TX_SIZE;
const PAGE: usize = 4096;

/// Where the buffers of a connection are in this memory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Buffers {
    pub rx_at: usize,
    pub rx_size: usize,
    pub tx_at: usize,
    pub tx_size: usize,
}

impl Buffers {
    pub const fn usual(number: usize) -> Self {
        assert!(number < LINKS);
        Self { rx_at: number * RX_SIZE, rx_size: RX_SIZE, tx_at: number * TX_SIZE, tx_size: TX_SIZE }
    }

    pub const fn large(number: usize) -> Self {
        assert!(number < LARGE_LINKS);
        Self {
            rx_at: LINKS * RX_SIZE + number * LARGE_RX_SIZE,
            rx_size: LARGE_RX_SIZE,
            tx_at: LINKS * TX_SIZE + number * LARGE_TX_SIZE,
            tx_size: LARGE_TX_SIZE,
        }
    }
}

/// Reasons to ask the server, that knows the details.
pub const ASK_TO_SEND: u32 = 1;
/// Once there is nothing left to read: the end, or an error.
pub const ASK_AT_THE_END: u32 = 2;
/// Even if there is something to read.
pub const ASK_TO_READ: u32 = 4;

/// What a program sleeps for.
pub const WAITS_TO_READ: u32 = 1;
pub const WAITS_TO_SEND: u32 = 2;

/// One connection. In a single page, whatever its number.
#[repr(C, align(64))]
#[derive(Default)]
pub struct Link {
    /// The socket, as the kernel names it. 0: none.
    handle: AtomicU32,
    state: AtomicU32,
    rx_ready: AtomicU32,
    /// Bytes that the server knows to be read: their room is free.
    rx_taken: AtomicU32,
    tx_at: AtomicU32,
    tx_room: AtomicU32,
    /// Number of the grant, and the bytes that the kernel has put in it. An odd number: there is no grant.
    tx: AtomicU64,
    // From here on, written by the kernel only, except when the link opens.
    rx_read: AtomicU32,
    waits: AtomicU32,
    /// Copies in progress: the buffers cannot go to another connection.
    busy: AtomicU32,
    // Written by the server when the link opens. In pages, but for the size.
    rx_place: AtomicU32,
    rx_size: AtomicU32,
    tx_place: AtomicU32,
}

const _: () = assert!(core::mem::size_of::<Link>() == 64);

/// What is common to all the links. In a single page.
#[repr(C, align(64))]
pub struct Bells {
    /// Where the buffers are, for the kernel: [`RX_MEMORY`] and [`TX_MEMORY`] bytes.
    pub rx_memory: AtomicU64,
    pub tx_memory: AtomicU64,
    asleep: AtomicU32,
    rung: [AtomicU64; LINKS.div_ceil(64)],
}

#[repr(C, align(4096))]
pub struct Links {
    pub bells: Bells,
    pub links: [Link; LINKS],
}

/// Where the links start in [`Links`].
pub const FIRST_LINK: usize = core::mem::offset_of!(Links, links);
const _: () = assert!(FIRST_LINK == 64 && core::mem::size_of::<Bells>() == 64);

/// Room for bytes to send, as the kernel sees it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Room {
    grant: u32,
    written: u32,
    /// Place of the first free byte in the memory of all the buffers.
    pub at: usize,
    pub size: usize,
}

const fn tx_word(grant: u32, written: u32) -> u64 {
    (grant as u64) << 32 | written as u64
}

/// For the kernel.
impl Link {
    /// To be called before anything else, then [`Self::leave`]. `false`: this link is not that of `handle` any more.
    #[must_use]
    pub fn enter(&self, handle: u32) -> bool {
        // Either the server sees this, and keeps the buffers, or the line after sees that the link is closed.
        self.busy.fetch_add(1, Ordering::SeqCst);
        let is_ours = handle != 0 && self.handle.load(Ordering::SeqCst) == handle;
        if !is_ours {
            self.leave();
        }
        is_ours
    }

    pub fn leave(&self) {
        self.busy.fetch_sub(1, Ordering::SeqCst);
    }

    pub fn state(&self) -> u32 {
        self.state.load(Ordering::Acquire)
    }

    fn rx_size(&self) -> usize {
        self.rx_size.load(Ordering::Acquire) as usize
    }

    /// Place in the memory of all the buffers, and number, of the bytes that wait, up to the end of the buffer.
    /// `None`: the numbers make no sense.
    pub fn received(&self) -> Option<(usize, usize)> {
        let (read, size) = (self.rx_read.load(Ordering::Acquire), self.rx_size());
        let waiting = self.rx_ready.load(Ordering::Acquire).wrapping_sub(read) as usize;
        if !size.is_power_of_two() || size > LARGE_RX_SIZE || waiting > size {
            return None;
        }
        let at = read as usize % size;
        Some((self.rx_place.load(Ordering::Acquire) as usize * PAGE + at, waiting.min(size - at)))
    }

    /// Bytes that wait in all.
    pub fn waiting(&self) -> usize {
        let waiting = self.rx_ready.load(Ordering::Acquire).wrapping_sub(self.rx_read.load(Ordering::Acquire));
        (waiting as usize).min(self.rx_size())
    }

    /// `size` bytes given by [`Self::received`] have been read. `true`: the server should know, it has room again.
    /// One reader at a time.
    pub fn take(&self, size: usize) -> bool {
        let read = self.rx_read.load(Ordering::Acquire).wrapping_add(size as u32);
        self.rx_read.store(read, Ordering::Release);
        read.wrapping_sub(self.rx_taken.load(Ordering::Acquire)) as usize >= self.rx_size() / 4
    }

    /// The room that is left in the grant.
    pub fn room(&self) -> Option<Room> {
        for _ in 0..8 {
            let word = self.tx.load(Ordering::Acquire);
            let (grant, written) = ((word >> 32) as u32, word as u32);
            if grant % 2 == 1 {
                return None;
            }
            let (at, room) = (self.tx_at.load(Ordering::Acquire) as usize, self.tx_room.load(Ordering::Acquire) as usize);
            fence(Ordering::Acquire);
            // Otherwise these are the numbers of another grant.
            if (self.tx.load(Ordering::Relaxed) >> 32) as u32 == grant {
                let end = at.checked_add(room).filter(|&end| end <= LARGE_TX_SIZE)?;
                let at = at.checked_add(written as usize).filter(|&at| at <= end)?;
                let place = self.tx_place.load(Ordering::Acquire) as usize * PAGE;
                return Some(Room { grant, written, at: place + at, size: end - at });
            }
        }
        None
    }

    /// `size` bytes are at the start of `room`. `false`: this room was taken back, they are lost. One writer at a time.
    #[must_use]
    pub fn give(&self, room: Room, size: usize) -> bool {
        debug_assert!(size <= room.size);
        let (now, then) = (tx_word(room.grant, room.written), tx_word(room.grant, room.written + size as u32));
        self.tx.compare_exchange(now, then, Ordering::AcqRel, Ordering::Relaxed).is_ok()
    }

    /// A program is about to sleep. What it sleeps for has to be looked at once more after this.
    pub fn wait_for(&self, what: u32) {
        self.waits.fetch_or(what, Ordering::SeqCst);
        fence(Ordering::SeqCst);
    }
}

/// For the server.
impl Link {
    /// Whether the kernel still copies: the buffers must stay as they are.
    pub fn is_busy(&self) -> bool {
        self.busy.load(Ordering::SeqCst) != 0
    }

    /// The bytes that come next will be at `rx_at` in their buffer. There is no room to send yet.
    pub fn open(&self, handle: u32, buffers: &Buffers, rx_at: usize) {
        debug_assert!(self.handle.load(Ordering::Relaxed) == 0 && buffers.rx_at % PAGE == 0 && buffers.tx_at % PAGE == 0);
        self.rx_place.store((buffers.rx_at / PAGE) as u32, Ordering::Relaxed);
        self.rx_size.store(buffers.rx_size as u32, Ordering::Relaxed);
        self.tx_place.store((buffers.tx_at / PAGE) as u32, Ordering::Relaxed);
        self.state.store(0, Ordering::Relaxed);
        self.waits.store(0, Ordering::Relaxed);
        for count in [&self.rx_ready, &self.rx_taken, &self.rx_read] {
            count.store(rx_at as u32, Ordering::Relaxed);
        }
        self.handle.store(handle, Ordering::SeqCst);
    }

    /// The kernel starts nothing new. What it is doing may go on: see [`Self::is_busy`].
    pub fn close(&self) {
        self.handle.store(0, Ordering::SeqCst);
        fence(Ordering::SeqCst);
    }

    pub fn set_state(&self, state: u32) -> bool {
        self.state.swap(state, Ordering::AcqRel) != state
    }

    /// Bytes that the kernel has read since the server last knew. More than `most` makes no sense.
    pub fn just_read(&self, most: usize) -> usize {
        let read = self.rx_read.load(Ordering::Acquire).wrapping_sub(self.rx_taken.load(Ordering::Relaxed));
        (read as usize).min(most)
    }

    /// Where the bytes start that the server has not freed, in a buffer of `size` bytes.
    pub fn rx_start(&self, size: usize) -> usize {
        self.rx_taken.load(Ordering::Relaxed) as usize % size
    }

    /// `size` bytes have been freed.
    pub fn free(&self, size: usize) {
        self.rx_taken.store(self.rx_taken.load(Ordering::Relaxed).wrapping_add(size as u32), Ordering::Release);
    }

    /// `queued` bytes wait after those that have been freed. `true` if some of them are new.
    pub fn set_received(&self, queued: usize) -> bool {
        let ready = self.rx_taken.load(Ordering::Relaxed).wrapping_add(queued as u32);
        self.rx_ready.swap(ready, Ordering::AcqRel) != ready
    }

    /// Bytes written in the grant so far.
    pub fn written(&self) -> u32 {
        self.tx.load(Ordering::Acquire) as u32
    }

    /// Takes the grant back, and says how much was written in it.
    pub fn take_back(&self) -> u32 {
        let mut word = self.tx.load(Ordering::Acquire);
        while (word >> 32) % 2 == 0 {
            let none = tx_word((word >> 32) as u32 + 1, 0);
            match self.tx.compare_exchange_weak(word, none, Ordering::AcqRel, Ordering::Acquire) {
                Ok(_) => return word as u32,
                Err(now) => word = now,
            }
        }
        0
    }

    /// Lends another piece, at `at` in its buffer. The former one must have been taken back.
    pub fn grant(&self, at: usize, room: usize) {
        let grant = (self.tx.load(Ordering::Relaxed) >> 32) as u32;
        debug_assert!(grant % 2 == 1 && at + room <= LARGE_TX_SIZE);
        fence(Ordering::Release);
        self.tx_at.store(at as u32, Ordering::Relaxed);
        self.tx_room.store(room as u32, Ordering::Relaxed);
        self.tx.store(tx_word(grant.wrapping_add(1), 0), Ordering::Release);
    }

    /// Makes the grant longer, never shorter.
    pub fn extend(&self, room: usize) -> bool {
        self.tx_room.fetch_max(room as u32, Ordering::AcqRel) < room as u32
    }

    /// Whether programs sleep for `what`, which has just changed. They are woken once.
    pub fn stop_waiting(&self, what: u32) -> bool {
        fence(Ordering::SeqCst);
        self.waits.load(Ordering::SeqCst) & what != 0 && self.waits.fetch_and(!what, Ordering::SeqCst) & what != 0
    }
}

impl Default for Links {
    fn default() -> Self {
        Self::new()
    }
}

impl Links {
    pub const fn new() -> Self {
        const NONE: Link = Link {
            handle: AtomicU32::new(0),
            state: AtomicU32::new(0),
            rx_ready: AtomicU32::new(0),
            rx_taken: AtomicU32::new(0),
            tx_at: AtomicU32::new(0),
            tx_room: AtomicU32::new(0),
            // No grant.
            tx: AtomicU64::new(tx_word(1, 0)),
            rx_read: AtomicU32::new(0),
            waits: AtomicU32::new(0),
            busy: AtomicU32::new(0),
            rx_place: AtomicU32::new(0),
            rx_size: AtomicU32::new(0),
            tx_place: AtomicU32::new(0),
        };
        let bells = Bells {
            rx_memory: AtomicU64::new(0),
            tx_memory: AtomicU64::new(0),
            asleep: AtomicU32::new(0),
            rung: [const { AtomicU64::new(0) }; LINKS.div_ceil(64)],
        };
        Self { bells, links: [NONE; LINKS] }
    }
}

impl Bells {
    /// Something has changed in this link. `true`: the server sleeps, a message has to wake it.
    pub fn ring(&self, number: usize) -> bool {
        self.rung[number / 64].fetch_or(1 << (number % 64), Ordering::SeqCst);
        fence(Ordering::SeqCst);
        self.asleep.load(Ordering::SeqCst) != 0 && self.asleep.swap(0, Ordering::SeqCst) != 0
    }

    /// The server is about to sleep. `false`: somebody has rung, it must not.
    #[must_use]
    pub fn sleep(&self) -> bool {
        self.asleep.store(1, Ordering::SeqCst);
        fence(Ordering::SeqCst);
        let is_quiet = self.rung.iter().all(|word| word.load(Ordering::SeqCst) == 0);
        if !is_quiet {
            self.wake();
        }
        is_quiet
    }

    pub fn wake(&self) {
        self.asleep.store(0, Ordering::SeqCst);
    }

    /// The links that have rung since the last time.
    pub fn answer(&self) -> impl Iterator<Item = usize> + '_ {
        self.rung.iter().enumerate().flat_map(|(i, word)| {
            let mut left = word.swap(0, Ordering::SeqCst);
            core::iter::from_fn(move || {
                let bit = (left != 0).then(|| left.trailing_zeros() as usize)?;
                left &= left - 1;
                Some(64 * i + bit)
            })
        })
    }
}
