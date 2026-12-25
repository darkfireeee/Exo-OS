//! # syscall/net_bridge/link.rs — The bytes of the TCP connections, without any message
//!
//! See `exo_wire::link`. When a connection goes well, a program reads and writes in the memory of `network_server`,
//! by the hands of the kernel. For anything else, the server is asked as before.

use exo_abi::errno::{EACCES, EFAULT, EINTR};
use exo_wire::link::{
    Bells, Link, Links, ASK_AT_THE_END, ASK_TO_READ, ASK_TO_SEND, FIRST_LINK, LINKS, RX_SIZE, TX_SIZE, WAITS_TO_READ, WAITS_TO_SEND,
};
use exo_wire::net::LINK_BELL;
use spin::Mutex;

use super::rpc::network_endpoint;
use super::socket_map::ResolvedNetSocket;
use crate::ipc::core::types::IpcError;
use crate::security::zero_trust::{process_restrictions, restriction_flags};
use crate::syscall::fs_bridge::{EPOLLIN, EPOLLOUT};
use crate::syscall::server_window::{ServerWindow, Shared, WindowLock};

// SAFETY: only atomic numbers.
unsafe impl Shared for Link {}
// SAFETY: as above.
unsafe impl Shared for Bells {}

/// The memory of the server that runs.
#[derive(Clone, Copy)]
struct Places {
    links: ServerWindow,
    received: ServerWindow,
    sent: ServerWindow,
}

static PLACES: Mutex<Option<Places>> = Mutex::new(None);

/// One program at a time reads a connection, and one writes to it. They may sleep meanwhile: their memory may not be
/// there yet.
static READERS: [WindowLock; LINKS] = [const { WindowLock::new() }; LINKS];
static WRITERS: [WindowLock; LINKS] = [const { WindowLock::new() }; LINKS];

/// `network_server` says where its links are.
pub(super) fn open(pid: u32, address: u64) {
    let places = || {
        let links = ServerWindow::new(pid, address, core::mem::size_of::<Links>())?;
        let mut memory = [0u8; 16];
        links.read(0, &mut memory).ok()?;
        let [received, sent] = [0, 8].map(|at| u64::from_le_bytes(core::array::from_fn(|i| memory[at + i])));
        Some(Places {
            links,
            received: ServerWindow::new(pid, received, LINKS * RX_SIZE)?,
            sent: ServerWindow::new(pid, sent, LINKS * TX_SIZE)?,
        })
    };
    *PLACES.lock() = places();
}

pub(super) fn close() {
    *PLACES.lock() = None;
}

/// What happened to the bytes of a program.
pub(super) enum Moved {
    Some(usize),
    /// Nothing now. If the program may sleep, the server knows it, and will ring.
    Nothing,
    /// The server knows more: it has to be asked.
    Ask,
}

/// A link that is that of the socket, until the end of this value: its memory goes to nobody else.
struct Entered {
    places: Places,
    number: usize,
}

impl Entered {
    /// `None` if this socket has no link, or has it no more.
    fn new(sock: &ResolvedNetSocket) -> Option<Self> {
        let (number, handle) = (sock.link?, sock.handle().ok()?);
        let places = (*PLACES.lock())?;
        let this = Self { places, number };
        let has_entered = this.with(|link| link.enter(handle)).ok()?;
        if has_entered {
            Some(this)
        } else {
            // Nothing to leave.
            core::mem::forget(this);
            None
        }
    }

    fn with<R>(&self, f: impl FnOnce(&Link) -> R) -> Result<R, i64> {
        self.places.links.with(FIRST_LINK + self.number * core::mem::size_of::<Link>(), f)
    }

    /// Tells the server that this link has changed.
    fn ring(&self) -> Result<(), i64> {
        const NOWAIT: u32 = 1;
        if self.places.links.with(0, |bells: &Bells| bells.ring(self.number))? {
            // If its mailbox is full, it is awake, or about to be.
            match crate::ipc::channel::raw::send_raw(network_endpoint()?, LINK_BELL, NOWAIT) {
                Ok(_) | Err(IpcError::WouldBlock) => {}
                // It is gone. The next question to it says so.
                Err(_) => close(),
            }
        }
        Ok(())
    }
}

impl Drop for Entered {
    fn drop(&mut self) {
        // If the server is gone, so is the link.
        let _is_gone = self.with(Link::leave).is_err();
    }
}

/// The server says what is wrong, unless it is the fault of the program.
fn or_ask(result: Result<Moved, i64>) -> Result<Moved, i64> {
    match result {
        Err(errno) if errno != EFAULT && errno != EINTR => Ok(Moved::Ask),
        result => result,
    }
}

/// As the server decides for the messages: a process that is punished sends nothing more, even by an open connection.
fn may_send(pid: u32) -> bool {
    use restriction_flags::{NO_INET, NO_NETWORK, SANDBOX_FULL};
    pid <= 1 || process_restrictions(pid) & (NO_INET | NO_NETWORK | SANDBOX_FULL) == 0
}

/// Sends at most `len` bytes of the current program. `may_sleep`: it does so if nothing can be sent.
pub(super) fn write(sock: &ResolvedNetSocket, from: u64, len: usize, may_sleep: bool) -> Result<Moved, i64> {
    match Entered::new(sock) {
        // The connection may come from another process.
        Some(_) if !may_send(sock.owner_pid) || !may_send(super::current_pid()) => Err(EACCES),
        Some(link) => or_ask(link.write(from, len, may_sleep)),
        None => Ok(Moved::Ask),
    }
}

/// Gives at most `len` bytes to the current program. `peek`: they stay. `may_sleep`: it does so if there are none.
pub(super) fn read(sock: &ResolvedNetSocket, to: u64, len: usize, peek: bool, may_sleep: bool) -> Result<Moved, i64> {
    match Entered::new(sock) {
        Some(link) => or_ask(link.read(to, len, peek, may_sleep)),
        None => Ok(Moved::Ask),
    }
}

/// What `poll` says, and how many bytes can be read. Whoever sleeps after this is woken. `None`: ask the server.
pub(super) fn poll(sock: &ResolvedNetSocket) -> Option<(u32, usize)> {
    let link = Entered::new(sock)?;
    let look = |link: &Link| (link.state() == 0).then(|| (link.waiting(), link.room().is_some_and(|room| room.size != 0)));
    let looked_twice = link.with(|link| {
        let (_, has_room) = look(link)?;
        link.wait_for(WAITS_TO_READ | if has_room { 0 } else { WAITS_TO_SEND });
        look(link)
    });
    let (waiting, has_room) = looked_twice.ok()??;
    Some((if waiting != 0 { EPOLLIN } else { 0 } | if has_room { EPOLLOUT } else { 0 }, waiting))
}

impl Entered {
    fn write(&self, from: u64, len: usize, may_sleep: bool) -> Result<Moved, i64> {
        let _writer = WRITERS[self.number].lock()?;
        let mut is_known_to_wait = !may_sleep;
        loop {
            let (state, room) = self.with(|link| (link.state(), link.room()))?;
            if state & ASK_TO_SEND != 0 {
                return Ok(Moved::Ask);
            }
            if let Some(room) = room.filter(|room| room.size != 0) {
                let size = room.size.min(len);
                self.places.sent.write_from_user(self.number * TX_SIZE + room.at, from, size)?;
                // Otherwise the server has taken this room back: another one is needed.
                if self.with(|link| link.give(room, size))? {
                    self.ring()?;
                    return Ok(Moved::Some(size));
                }
            } else if is_known_to_wait {
                return Ok(Moved::Nothing);
            } else {
                self.with(|link| link.wait_for(WAITS_TO_SEND))?;
                is_known_to_wait = true;
            }
        }
    }

    fn read(&self, to: u64, len: usize, peek: bool, may_sleep: bool) -> Result<Moved, i64> {
        let _reader = READERS[self.number].lock()?;
        let mut is_known_to_wait = !may_sleep;
        loop {
            // The state first: with the end, all that came before it is there.
            let (state, received) = self.with(|link| (link.state(), link.received()))?;
            let (Some((at, waiting)), 0) = (received, state & ASK_TO_READ) else {
                return Ok(Moved::Ask);
            };
            if waiting != 0 {
                let size = waiting.min(len);
                self.places.received.read_to_user(self.number * RX_SIZE + at, to, size)?;
                if !peek && self.with(|link| link.take(size))? {
                    self.ring()?;
                }
                return Ok(Moved::Some(size));
            }
            if state & ASK_AT_THE_END != 0 {
                return Ok(Moved::Ask);
            }
            if is_known_to_wait {
                return Ok(Moved::Nothing);
            }
            self.with(|link| link.wait_for(WAITS_TO_READ))?;
            is_known_to_wait = true;
        }
    }
}
