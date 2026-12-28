//! How long the connections live that no program holds: those that a program has closed, and those that
//! nobody has accepted yet.

use super::domains::{socket_set_for, with_room_for, SocketDomain};
use super::storage::{give_back, ip_listen_addr, make_tcp_socket, memory_of, smoltcp_now_ms};
use super::{SmoltcpIface, LISTENER_POOL_SLOTS, SOCKET_STORAGE_LEN};
use crate::buf_pool::NetBufPool;
use crate::socket_table::{SocketKind, SocketSnapshot, SocketState};
use crate::virtio_device::ExoNetDevice;
use smoltcp::iface::SocketHandle;
use smoltcp::socket::tcp;
use smoltcp::time::{Duration, Instant};
use smoltcp::wire::IpListenEndpoint;

/// Without any progress, a closed connection is given up. As Linux does (`tcp_fin_timeout`).
const CLOSING: Duration = Duration::from_secs(60);
/// The peer has asked for a connection and has not confirmed it: its address may be false.
const HALF_OPEN: Duration = Duration::from_secs(10);

/// `left` bytes were still to be sent when the wait started.
#[derive(Clone, Copy)]
pub(super) struct Deadline {
    at: Instant,
    left: usize,
}

impl SmoltcpIface {
    /// Closes a socket for its program. A connection goes on here until the peer has got everything, and
    /// the end: the program has been told that its bytes were sent.
    pub fn close_socket_graceful(
        &mut self,
        snapshot: &SocketSnapshot,
        device: &mut ExoNetDevice,
        pool: &NetBufPool,
    ) {
        let connection = self
            .socket_slot_by_exo_handle(snapshot.handle)
            .filter(|_| snapshot.kind == SocketKind::Tcp && snapshot.state != SocketState::Listening)
            .and_then(|slot| Some((slot, self.socket_handles[slot]?)));
        let Some((slot, handle)) = connection else {
            self.unregister_socket(snapshot.handle);
            return;
        };
        // What the program has written before goes, and what it has read is not lost.
        self.settle(slot);
        self.close_link(slot);
        let domain = self.socket_domains[slot];
        let left = {
            let mut sockets = socket_set_for(domain);
            let socket = sockets.get_mut::<tcp::Socket>(handle);
            // Bytes that the program never read: the peer must know that they are lost (RFC 2525, 2.17).
            if socket.recv_queue() > 0 || (snapshot.linger_onoff != 0 && snapshot.linger_secs == 0) {
                socket.abort();
            } else {
                socket.close();
            }
            socket.send_queue()
        };
        self.socket_exo_handles[slot] = 0;
        self.deadlines[slot] = Some(Deadline { at: self.now() + CLOSING, left });
        if domain.is_inside() {
            let _ = self.poll_loopback();
        } else {
            let _ = self.poll_egress(device, pool);
        }
        self.end_closed();
    }

    fn now(&self) -> Instant {
        smoltcp_now_ms(self.egress_ticks)
    }

    fn is_closing(&self, slot: usize) -> bool {
        self.socket_exo_handles[slot] == 0 && self.deadlines[slot].is_some()
    }

    pub(super) fn free_slot(&mut self, slot: usize) {
        self.close_link(slot);
        if let Some(handle) = self.socket_handles[slot].take() {
            let _ = socket_set_for(self.socket_domains[slot]).remove(handle);
        }
        self.socket_domains[slot] = SocketDomain::External;
        self.socket_exo_handles[slot] = 0;
        self.deadlines[slot] = None;
    }

    /// Frees the places of the closed connections that are over. To be called often.
    pub fn end_closed(&mut self) {
        let now = self.now();
        for slot in 0..SOCKET_STORAGE_LEN {
            let (Some(deadline), Some(handle)) = (self.deadlines[slot], self.socket_handles[slot]) else {
                continue;
            };
            if !self.is_closing(slot) {
                continue;
            }
            let mut sockets = socket_set_for(self.socket_domains[slot]);
            let socket = sockets.get_mut::<tcp::Socket>(handle);
            let left = socket.send_queue();
            // With an address, the peer has not been told yet.
            let over = socket.state() == tcp::State::Closed && socket.remote_endpoint().is_none();
            if over || (now >= deadline.at && socket.state() == tcp::State::Closed) {
                self.free_slot(slot);
            } else if socket.recv_queue() > 0 || now >= deadline.at {
                // The peer goes on talking to nobody, or says nothing.
                socket.abort();
                self.deadlines[slot] = Some(Deadline { at: now + Duration::from_secs(1), left: 0 });
            } else if left < deadline.left {
                self.deadlines[slot] = Some(Deadline { at: now + CLOSING, left });
            }
        }
        self.give_back_unused();
    }

    /// The large buffers of the connections that are over go back to the machine, once the kernel has finished with
    /// them.
    fn give_back_unused(&mut self) {
        let handles = &self.socket_handles;
        self.places.take_unused(|slot| handles[slot].is_none() && !Self::is_in_use(slot)).for_each(give_back);
    }

    /// Large buffers for a connection that starts, if need be those of one that is over for both sides, and that only
    /// waits for packets that are late.
    pub(super) fn enlarge(&mut self, slot: usize) -> bool {
        if self.places.enlarge(slot) {
            return true;
        }
        let is_late = |&other: &usize| {
            self.places.is_large(other)
                && !Self::is_in_use(other)
                && self.closing_socket(other, |socket| socket.state() == tcp::State::TimeWait) == Some(true)
        };
        let Some(late) = (0..SOCKET_STORAGE_LEN).find(is_late) else {
            return false;
        };
        self.free_slot(late);
        self.give_back_unused();
        self.places.enlarge(slot)
    }

    /// A free place, if need be that of the closed connection that has the least to lose.
    pub(super) fn take_free_slot(&mut self) -> Option<usize> {
        self.give_back_unused();
        if let Some(slot) = (0..SOCKET_STORAGE_LEN).find(|&slot| self.socket_handles[slot].is_none() && !Self::is_in_use(slot)) {
            return Some(slot);
        }
        let slot = (0..SOCKET_STORAGE_LEN).filter(|&slot| self.is_closing(slot) && !Self::is_in_use(slot)).min_by_key(|&slot| {
            let left = self.closing_socket(slot, |socket| (socket.state() != tcp::State::TimeWait, socket.send_queue()));
            (left, self.deadlines[slot].map(|deadline| deadline.at))
        })?;
        self.free_slot(slot);
        self.give_back_unused();
        Some(slot)
    }

    fn closing_socket<R>(&self, slot: usize, read: impl FnOnce(&tcp::Socket<'static>) -> R) -> Option<R> {
        let handle = self.socket_handles[slot].filter(|_| self.is_closing(slot))?;
        Some(read(socket_set_for(self.socket_domains[slot]).get::<tcp::Socket>(handle)))
    }

    /// Whether a connection that is closing still uses this local port.
    pub fn port_is_closing(&self, port: u16) -> bool {
        (0..SOCKET_STORAGE_LEN).any(|slot| {
            self.closing_socket(slot, |socket| socket.local_endpoint().is_some_and(|local| local.port == port))
                .unwrap_or(false)
        })
    }

    /// Makes every waiting place of the listeners listen. Those of connections that ended before anybody
    /// accepted them would be lost otherwise: a few visitors that leave at once would close the service.
    pub fn refresh_listeners(&mut self) {
        let now = self.now();
        for pool in 0..self.listener_pools.len() {
            for place in 0..LISTENER_POOL_SLOTS {
                let listener = self.listener_pools[pool];
                let Some(domain) = listener.domains[place].filter(|_| listener.active) else {
                    continue;
                };
                let slot = match listener.slots[place] {
                    Some(slot) => {
                        self.migrate_socket_domain(slot, domain);
                        slot
                    }
                    None => {
                        let Some(slot) = self.take_free_slot() else {
                            continue;
                        };
                        self.socket_handles[slot] = Some(with_room_for(domain).add(make_tcp_socket(memory_of(self.places.of(slot)), domain)));
                        self.socket_domains[slot] = domain;
                        self.socket_exo_handles[slot] = listener.listener_exo_handle;
                        self.deadlines[slot] = None;
                        self.listener_pools[pool].slots[place] = Some(slot);
                        slot
                    }
                };
                if let Some(handle) = self.socket_handles[slot] {
                    self.listen_again(slot, handle, now, &listener.listener);
                }
            }
        }
    }

    fn listen_again(&mut self, slot: usize, handle: SocketHandle, now: Instant, listener: &SocketSnapshot) {
        let mut sockets = socket_set_for(self.socket_domains[slot]);
        let socket = sockets.get_mut::<tcp::Socket>(handle);
        match (socket.state(), self.deadlines[slot]) {
            (tcp::State::SynReceived, None) => {
                self.deadlines[slot] = Some(Deadline { at: now + HALF_OPEN, left: 0 });
            }
            // Refused: the peer has not been told yet.
            (tcp::State::Closed, None) if socket.remote_endpoint().is_some() => {
                self.deadlines[slot] = Some(Deadline { at: now + Duration::from_secs(1), left: 0 });
            }
            (tcp::State::Closed, Some(deadline)) if socket.remote_endpoint().is_some() && now < deadline.at => {}
            (tcp::State::SynReceived, Some(deadline)) if now < deadline.at => {}
            (tcp::State::SynReceived | tcp::State::Closed, _) => {
                self.deadlines[slot] = None;
                socket.abort();
                // Only a port of 0 is refused, and such a listener has no places.
                let _ = socket.listen(IpListenEndpoint { addr: ip_listen_addr(listener.local_addr), port: listener.local_port });
            }
            (tcp::State::Listen, _) => self.deadlines[slot] = None,
            _ => {}
        }
    }
}
