//! Modular smoltcp TCP/UDP/ICMP + loopback stack for `network_server`.

mod domains;
mod iface_ops;
mod ipv6;
mod lifetime;
mod link;
mod local;
mod phy_dev;
mod socket_io;
mod storage;

pub(crate) use link::LINKS;
pub(crate) use storage::{make_tcp_memory, now_ms, random_u64, read_clock};

use crate::links::Side;
use crate::places::Places;
use crate::ndp::Autoconf;
use crate::socket_table::{SocketSnapshot, MAX_SOCKETS};
use domains::SocketDomain;
use smoltcp::iface::{Interface, SocketHandle};

pub(super) const LISTEN_BACKLOG_SLOTS: usize = 4;
pub(super) const LISTENER_POOL_SLOTS: usize = LISTEN_BACKLOG_SLOTS * 2;
pub(super) const EXTRA_SLOTS: usize = 33;
pub(super) const SOCKET_STORAGE_LEN: usize = MAX_SOCKETS + EXTRA_SLOTS;
pub(super) const MAX_LISTENERS: usize = 8;
pub(super) const EPOLLIN: u32 = 0x0001;
pub(super) const EPOLLOUT: u32 = 0x0004;
pub(super) const EPOLLERR: u32 = 0x0008;
pub(super) const EPOLLHUP: u32 = 0x0010;
pub(super) const EPOLLRDHUP: u32 = 0x2000;

#[derive(Clone, Copy)]
pub(super) struct ListenerPool {
    pub(super) active: bool,
    pub(super) listener_exo_handle: u32,
    pub(super) listener: SocketSnapshot,
    pub(super) slots: [Option<usize>; LISTENER_POOL_SLOTS],
    /// Where each place listens. `None`: this listener has fewer places.
    domains: [Option<SocketDomain>; LISTENER_POOL_SLOTS],
}

impl ListenerPool {
    pub(super) const fn empty() -> Self {
        Self {
            active: false,
            listener_exo_handle: 0,
            listener: SocketSnapshot::empty(),
            slots: [None; LISTENER_POOL_SLOTS],
            domains: [None; LISTENER_POOL_SLOTS],
        }
    }
}

pub struct SmoltcpIface {
    pub(super) mac: [u8; 6],
    pub(super) ip: u32,
    pub(super) prefix_len: u8,
    pub(super) gateway: u32,
    pub(super) ingress_ticks: u64,
    pub(super) egress_ticks: u64,
    pub(super) iface: Option<Interface>,
    pub(super) lo_iface: Option<Interface>,
    pub(super) socket_handles: [Option<SocketHandle>; SOCKET_STORAGE_LEN],
    socket_domains: [SocketDomain; SOCKET_STORAGE_LEN],
    pub(super) socket_exo_handles: [u32; SOCKET_STORAGE_LEN],
    sides: [Side; SOCKET_STORAGE_LEN],
    places: Places,
    /// For connections that no program holds.
    deadlines: [Option<lifetime::Deadline>; SOCKET_STORAGE_LEN],
    pub(super) listener_pools: [ListenerPool; MAX_LISTENERS],
    pub(super) dhcp_slot: Option<usize>,
    /// Whether the IPv4 address above can be used.
    pub(super) has_ipv4: bool,
    ipv6: Option<Autoconf>,
    ndp_slot: Option<usize>,
}

pub enum TcpConnectStatus {
    Pending,
    Established,
    Failed,
}
