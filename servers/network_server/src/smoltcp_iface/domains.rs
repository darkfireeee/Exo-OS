//! The sets of sockets, and which one a packet is for.
//!
//! `smoltcp` gives a packet to the first socket that has its port. What must not be taken by another
//! is therefore in another set: the connections inside the machine, and the sockets for IPv6 only,
//! whose port another program may have for IPv4.

use super::SOCKET_STORAGE_LEN;
use core::cell::UnsafeCell;
use core::mem::MaybeUninit;
use exo_syscall_abi::Ip;
use smoltcp::iface::{SocketSet, SocketStorage};
use smoltcp::socket::Socket;
use smoltcp::socket::tcp::CongestionControl;
use smoltcp::time::Duration;

const TCP: u8 = 6;
const UDP: u8 = 17;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum SocketDomain {
    External,
    Loopback,
    /// `IPV6_V6ONLY`
    ExternalV6,
    LoopbackV6,
}

impl SocketDomain {
    pub(super) const OUTSIDE: [Self; 2] = [Self::External, Self::ExternalV6];
    pub(super) const INSIDE: [Self; 2] = [Self::Loopback, Self::LoopbackV6];

    const fn new(is_inside: bool, only_v6: bool) -> Self {
        match (is_inside, only_v6) {
            (false, false) => Self::External,
            (true, false) => Self::Loopback,
            (false, true) => Self::ExternalV6,
            (true, true) => Self::LoopbackV6,
        }
    }

    /// For a connection to or from this address.
    pub(super) const fn of(ip: Ip, only_v6: bool) -> Self {
        Self::new(ip.is_loopback(), only_v6)
    }

    pub(super) const fn is_inside(self) -> bool {
        matches!(self, Self::Loopback | Self::LoopbackV6)
    }

    /// How long a small piece may wait for its acknowledgement, in the hope that an answer carries it. The other side
    /// often sends nothing more meanwhile. Inside, a packet costs less than this wait.
    pub(super) const fn acknowledgement_delay(self) -> Option<Duration> {
        if self.is_inside() { None } else { Some(Duration::from_millis(10)) }
    }

    /// Without it, a slow link is flooded, and loses most of what is sent. This one is that of Linux. Inside, there is no
    /// router to fill.
    pub(super) const fn congestion_control(self) -> CongestionControl {
        if self.is_inside() { CongestionControl::None } else { CongestionControl::Cubic }
    }

    pub(super) fn is_empty(self) -> bool {
        socket_set_for(self).iter().next().is_none()
    }
}

struct Places {
    places: UnsafeCell<[MaybeUninit<SocketStorage<'static>>; SOCKET_STORAGE_LEN]>,
    initialized: UnsafeCell<bool>,
    /// All the places after that many are empty: nobody looks at them for each packet.
    used: UnsafeCell<usize>,
}

// SAFETY: network_server serializes access to SmoltcpIface under NETWORK_SERVICE.
unsafe impl Sync for Places {}

static SETS: [Places; 4] = [const {
    Places { places: UnsafeCell::new([const { MaybeUninit::uninit() }; SOCKET_STORAGE_LEN]), initialized: UnsafeCell::new(false), used: UnsafeCell::new(0) }
}; 4];

/// The sockets of `domain`, to be used. There is no room for a new one: see [`with_room_for`].
pub(super) fn socket_set_for(domain: SocketDomain) -> SocketSet<'static> {
    let places = places_of(domain);
    // SAFETY: as in `places_of`.
    let used = unsafe { &mut *SETS[domain as usize].used.get() };
    while *used != 0 && !places[*used - 1].is_used() {
        *used -= 1;
    }
    SocketSet::new(&mut places[..*used])
}

/// The same with all its places, to add a socket: it takes the first one that is free.
pub(super) fn with_room_for(domain: SocketDomain) -> SocketSet<'static> {
    let places = places_of(domain);
    // SAFETY: as in `places_of`. The next `socket_set_for` finds the last one.
    unsafe { *SETS[domain as usize].used.get() = SOCKET_STORAGE_LEN };
    SocketSet::new(places)
}

fn places_of(domain: SocketDomain) -> &'static mut [SocketStorage<'static>] {
    let set = &SETS[domain as usize];
    // SAFETY: a single service thread uses this storage under the global NETWORK_SERVICE mutex.
    unsafe {
        let places = &mut *set.places.get();
        if !core::mem::replace(&mut *set.initialized.get(), true) {
            places.fill_with(|| MaybeUninit::new(SocketStorage::EMPTY));
        }
        core::slice::from_raw_parts_mut(places.as_mut_ptr() as *mut SocketStorage<'static>, SOCKET_STORAGE_LEN)
    }
}

pub(super) fn ext_socket_set() -> SocketSet<'static> {
    socket_set_for(SocketDomain::External)
}

/// Where the socket is that `packet` is for. Datagrams never go to the sets of the inside: see `local.rs`.
pub(super) fn domain_for(packet: &[u8], is_inside: bool) -> SocketDomain {
    let is_v6 = packet.first().is_some_and(|first| first >> 4 == 6);
    let protocol = packet.get(if is_v6 { 6 } else { 9 });
    let is_inside = is_inside && protocol == Some(&TCP);
    let only_v6 = SocketDomain::new(is_inside, true);
    let is_there = is_v6 && packet.get(42..44).is_some_and(|port| {
        let port = u16::from_be_bytes([port[0], port[1]]);
        socket_set_for(only_v6).iter().any(|(_, socket)| match socket {
            Socket::Udp(socket) => protocol == Some(&UDP) && socket.endpoint().port == port,
            Socket::Tcp(socket) => {
                let is_connected = || socket.local_endpoint().is_some_and(|local| local.port == port);
                protocol == Some(&TCP) && (socket.listen_endpoint().port == port || is_connected())
            }
            _ => false,
        })
    });
    if is_there { only_v6 } else { SocketDomain::new(is_inside, false) }
}
