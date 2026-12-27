//! The sockets of everyone, by their handles.

use exo_syscall_abi as syscall;
use exo_syscall_abi::Ip;
use super::kinds::{
    HANDLE_GENERATION_MASK, HANDLE_INDEX_MASK, HANDLE_TAG, HANDLE_TAG_MASK, MAX_SOCKETS, SocketKind,
    SocketState, speaks,
};
use super::record::{SocketRecord, SocketSnapshot};

pub struct SocketTable {
    pub(super) sockets: [SocketRecord; MAX_SOCKETS],
    /// Makes the ports of outgoing connections hard to guess.
    pub(super) port_secret: u64,
    pub(super) ports_given: u64,
}

impl SocketTable {
    pub const fn new() -> Self {
        Self {
            sockets: [SocketRecord::empty(); MAX_SOCKETS],
            port_secret: 0,
            ports_given: 0,
        }
    }

    /// Must be called with a random number before the first connection: whoever guesses the port
    /// and the sequence numbers of a connection can write into it from anywhere.
    ///
    /// The numbers of the sockets start anywhere too: those that programs still hold from the server
    /// that ran before are not good here.
    pub fn set_port_secret(&mut self, secret: u64) {
        self.port_secret = secret;
        for (index, socket) in self.sockets.iter_mut().enumerate() {
            socket.generation = next_generation(mix(secret ^ mix(!(index as u64))) as u16);
        }
    }

    /// A place for one more socket of this program. One that already has many leaves some for the others: it never has
    /// more than three times what is free. A server of the system takes the last one if it has to.
    fn place_for(&self, owner_pid: u32) -> Result<usize, i64> {
        let count = |is_counted: &dyn Fn(&SocketRecord) -> bool| self.sockets.iter().filter(|entry| is_counted(entry)).count();
        let free = count(&|entry| !entry.active);
        let own = count(&|entry| entry.active && entry.owner_pid == owner_pid);
        if own >= 3 * free && syscall::peer_service_class(owner_pid) == syscall::SVC_UNKNOWN {
            return Err(syscall::EMFILE);
        }
        self.sockets.iter().position(|entry| !entry.active).ok_or(syscall::EMFILE)
    }

    pub fn open(&mut self, owner_pid: u32, kind: SocketKind, is_v6: bool) -> Result<SocketSnapshot, i64> {
        let idx = self.place_for(owner_pid)?;
        let generation = next_generation(self.sockets[idx].generation);
        self.sockets[idx] = SocketRecord {
            active: true,
            generation,
            owner_pid,
            kind,
            is_v6,
            state: SocketState::Open,
            ..SocketRecord::empty()
        };
        Ok(self.snapshot(idx))
    }

    /// The socket of a connection that `listener` has received. Its addresses come with it.
    pub fn open_accepted(&mut self, listener: &SocketSnapshot) -> Result<SocketSnapshot, i64> {
        let idx = self.place_for(listener.owner_pid)?;
        let generation = next_generation(self.sockets[idx].generation);
        self.sockets[idx] = SocketRecord {
            active: true,
            generation,
            owner_pid: listener.owner_pid,
            kind: SocketKind::Tcp,
            state: SocketState::Connected,
            is_v6: listener.is_v6,
            only_v6: listener.only_v6,
            local_addr: listener.local_addr,
            local_port: listener.local_port,
            ..SocketRecord::empty()
        };
        Ok(self.snapshot(idx))
    }

    pub fn close(&mut self, owner_pid: u32, handle: u32) -> Result<SocketSnapshot, i64> {
        let idx = self.lookup_owned(owner_pid, handle)?;
        let snapshot = self.snapshot(idx);
        if snapshot.kind == SocketKind::Tcp && snapshot.state == SocketState::Connecting {
            // Whoever searches does not wait for the end.
            snapshot.report_no_answer();
        }
        let generation = self.sockets[idx].generation;
        self.sockets[idx] = SocketRecord {
            generation,
            ..SocketRecord::empty()
        };
        Ok(snapshot)
    }

    pub fn snapshot_owned(&self, owner_pid: u32, handle: u32) -> Result<SocketSnapshot, i64> {
        let idx = self.lookup_owned(owner_pid, handle)?;
        Ok(self.snapshot(idx))
    }

    /// Place and state of a socket, whoever has it.
    pub fn find(&self, handle: u32) -> Option<(usize, SocketSnapshot)> {
        self.lookup_any(handle).map(|idx| (idx, self.snapshot(idx)))
    }

    pub(super) fn snapshot(&self, idx: usize) -> SocketSnapshot {
        let s = self.sockets[idx];
        SocketSnapshot {
            handle: handle_for(idx, s.generation),
            owner_pid: s.owner_pid,
            kind: s.kind,
            state: s.state,
            is_v6: s.is_v6,
            only_v6: s.only_v6,
            local_addr: s.local_addr,
            local_port: s.local_port,
            remote_addr: s.remote_addr,
            remote_port: s.remote_port,
            pending_rx: s.pending_rx,
            tx_bytes: s.tx_bytes,
            rx_bytes: s.rx_bytes,
            shutdown_rd: s.shutdown_rd,
            shutdown_wr: s.shutdown_wr,
            so_error: s.so_error,
            backlog: s.backlog,
            nodelay: s.nodelay,
            ttl: s.ttl,
            reuseaddr: s.reuseaddr,
            broadcast: s.broadcast,
            multicast_loop: s.multicast_loop,
            multicast_ttl: s.multicast_ttl,
            linger_onoff: s.linger_onoff,
            linger_secs: s.linger_secs,
        }
    }

    pub(super) fn lookup_any(&self, handle: u32) -> Option<usize> {
        if handle & HANDLE_TAG_MASK != HANDLE_TAG {
            return None;
        }
        let idx = (handle & HANDLE_INDEX_MASK) as usize;
        if idx >= MAX_SOCKETS {
            return None;
        }
        let generation = ((handle >> 16) & HANDLE_GENERATION_MASK) as u16;
        let s = self.sockets[idx];
        if !s.active || s.generation != generation {
            return None;
        }
        Some(idx)
    }

    pub(super) fn lookup_owned(&self, owner_pid: u32, handle: u32) -> Result<usize, i64> {
        if handle & HANDLE_TAG_MASK != HANDLE_TAG {
            return Err(syscall::EBADF);
        }
        let idx = (handle & HANDLE_INDEX_MASK) as usize;
        if idx >= MAX_SOCKETS {
            return Err(syscall::EBADF);
        }
        let generation = ((handle >> 16) & HANDLE_GENERATION_MASK) as u16;
        let s = self.sockets[idx];
        if !s.active || s.generation != generation {
            return Err(syscall::EBADF);
        }
        if s.owner_pid != owner_pid {
            return Err(syscall::EPERM);
        }
        Ok(idx)
    }

    /// An IPv4 socket does not know the addresses of IPv6. The other way, it depends.
    pub(super) fn check_kind(&self, idx: usize, ip: Ip) -> Result<(), i64> {
        let socket = &self.sockets[idx];
        match speaks(socket.is_v6, socket.only_v6, ip) || (socket.is_v6 && ip == Ip::ANY) {
            true => Ok(()),
            false if socket.is_v6 => Err(syscall::ENETUNREACH),
            false => Err(syscall::EAFNOSUPPORT),
        }
    }
}

/// The local address of a socket that goes there without having chosen one.
pub(super) const fn local_for(remote: Ip) -> Ip {
    match (remote.is_loopback(), remote.is_v4()) {
        (true, true) => Ip::LOOPBACK_V4,
        (true, false) => Ip::LOOPBACK_V6,
        _ => Ip::ANY,
    }
}

/// Mixes all the bits of a number (finaliser of SplitMix64).
pub(super) const fn mix(value: u64) -> u64 {
    let value = (value.wrapping_add(0x9E37_79B9_7F4A_7C15) ^ (value >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    let value = (value ^ (value >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    value ^ (value >> 31)
}

/// A handle has room for these bits only: a larger number would never be found again.
const fn next_generation(generation: u16) -> u16 {
    let next = generation.wrapping_add(1) & HANDLE_GENERATION_MASK as u16;
    if next == 0 { 1 } else { next }
}

const fn handle_for(idx: usize, generation: u16) -> u32 {
    HANDLE_TAG | (((generation as u32) & HANDLE_GENERATION_MASK) << 16) | (idx as u32)
}
