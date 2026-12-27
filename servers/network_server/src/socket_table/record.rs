//! One socket, and what others may see of it.

use exo_syscall_abi::Ip;
use super::kinds::{SocketKind, SocketState, report_no_answer, speaks};

#[derive(Clone, Copy)]
pub struct SocketSnapshot {
    pub handle: u32,
    pub owner_pid: u32,
    pub kind: SocketKind,
    pub state: SocketState,
    /// An IPv6 socket, that also speaks IPv4 unless `only_v6`.
    pub is_v6: bool,
    pub only_v6: bool,
    pub local_addr: Ip,
    pub local_port: u16,
    pub remote_addr: Ip,
    pub remote_port: u16,
    pub pending_rx: u32,
    pub tx_bytes: u64,
    pub rx_bytes: u64,
    pub shutdown_rd: bool,
    pub shutdown_wr: bool,
    pub so_error: i32,
    pub backlog: u32,
    pub nodelay: bool,
    pub ttl: u8,
    pub reuseaddr: bool,
    pub broadcast: bool,
    pub multicast_loop: bool,
    pub multicast_ttl: u8,
    pub linger_onoff: i32,
    pub linger_secs: i32,
}

impl SocketSnapshot {
    pub(super) fn report_no_answer(&self) {
        report_no_answer(self.owner_pid, self.remote_addr, self.remote_port);
    }

    pub const fn empty() -> Self {
        Self {
            handle: 0,
            owner_pid: 0,
            kind: SocketKind::Udp,
            state: SocketState::Closed,
            is_v6: false,
            only_v6: false,
            local_addr: Ip::ANY,
            local_port: 0,
            remote_addr: Ip::ANY,
            remote_port: 0,
            pending_rx: 0,
            tx_bytes: 0,
            rx_bytes: 0,
            shutdown_rd: false,
            shutdown_wr: false,
            so_error: 0,
            backlog: 0,
            nodelay: false,
            ttl: 64,
            reuseaddr: false,
            broadcast: false,
            multicast_loop: true,
            multicast_ttl: 1,
            linger_onoff: 0,
            linger_secs: 0,
        }
    }
}

impl SocketSnapshot {
    /// Whether what comes from there is for this socket. Once connected, it only hears its peer.
    pub fn hears(&self, from: Ip, port: u16) -> bool {
        let is_peer = self.remote_addr == from && (self.remote_port == port || self.kind == SocketKind::Raw);
        speaks(self.is_v6, self.only_v6, from) && (self.state != SocketState::Connected || is_peer)
    }
}

#[derive(Clone, Copy)]
pub(super) struct SocketRecord {
    pub(super) active: bool,
    pub(super) generation: u16,
    pub(super) owner_pid: u32,
    pub(super) kind: SocketKind,
    pub(super) state: SocketState,
    pub(super) is_v6: bool,
    pub(super) only_v6: bool,
    pub(super) local_addr: Ip,
    pub(super) local_port: u16,
    pub(super) remote_addr: Ip,
    pub(super) remote_port: u16,
    pub(super) pending_rx: u32,
    pub(super) tx_bytes: u64,
    pub(super) rx_bytes: u64,
    pub(super) shutdown_rd: bool,
    pub(super) shutdown_wr: bool,
    pub(super) so_error: i32,
    pub(super) backlog: u32,
    pub(super) nodelay: bool,
    pub(super) ttl: u8,
    pub(super) reuseaddr: bool,
    pub(super) broadcast: bool,
    pub(super) multicast_loop: bool,
    pub(super) multicast_ttl: u8,
    pub(super) linger_onoff: i32,
    pub(super) linger_secs: i32,
    pub(super) connect_started_tick: u64,
}

impl SocketRecord {
    pub(super) const fn empty() -> Self {
        Self {
            active: false,
            generation: 0,
            owner_pid: 0,
            kind: SocketKind::Udp,
            state: SocketState::Closed,
            is_v6: false,
            only_v6: false,
            local_addr: Ip::ANY,
            local_port: 0,
            remote_addr: Ip::ANY,
            remote_port: 0,
            pending_rx: 0,
            tx_bytes: 0,
            rx_bytes: 0,
            shutdown_rd: false,
            shutdown_wr: false,
            so_error: 0,
            backlog: 0,
            nodelay: false,
            ttl: 64,
            reuseaddr: false,
            broadcast: false,
            multicast_loop: true,
            multicast_ttl: 1,
            linger_onoff: 0,
            linger_secs: 0,
            connect_started_tick: 0,
        }
    }
}

impl SocketRecord {
    /// Whether what goes to one place could be for the other.
    pub(super) fn overlaps(&self, other: &Self) -> bool {
        let same = self.local_addr.is_any() || other.local_addr.is_any() || self.local_addr == other.local_addr;
        let of_kind = |record: &Self, example: Ip| {
            let own = record.local_addr;
            speaks(record.is_v6, record.only_v6, example) && (own.is_any() || own.is_v4() == example.is_v4())
        };
        same && [Ip::LOOPBACK_V4, Ip::LOOPBACK_V6].into_iter().any(|example| of_kind(self, example) && of_kind(other, example))
    }
}
