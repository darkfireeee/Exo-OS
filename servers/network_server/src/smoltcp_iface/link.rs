//! The connections whose bytes the kernel reads and writes itself: see `exo_wire::link` and `crate::links`.

use super::domains::socket_set_for;
use super::storage::memory_of;
use super::{SmoltcpIface, SOCKET_STORAGE_LEN};
use crate::socket_table::{SocketKind, SocketSnapshot, SocketState, SocketTable};
use exo_syscall_abi::link::{
    Links, ASK_AT_THE_END, ASK_TO_READ, ASK_TO_SEND, LINKS as LINK_COUNT, WAITS_TO_READ, WAITS_TO_SEND,
};
use smoltcp::socket::tcp;

const _: () = assert!(SOCKET_STORAGE_LEN == LINK_COUNT);

/// The link of a connection has the number of its place.
pub(crate) static LINKS: Links = Links::new();

/// Why the kernel has to ask this server. A connection that goes well gives no reason.
fn reasons(snapshot: &SocketSnapshot, socket: &tcp::Socket) -> u32 {
    let has_failed = snapshot.so_error != 0;
    let is_sending = snapshot.state == SocketState::Connected && !snapshot.shutdown_wr && socket.may_send();
    let is_receiving = matches!(socket.state(), tcp::State::Established | tcp::State::FinWait1 | tcp::State::FinWait2);
    let reason = |is_true, reason| if is_true { reason } else { 0 };
    reason(has_failed || !is_sending, ASK_TO_SEND)
        | reason(has_failed || !is_receiving, ASK_AT_THE_END)
        | reason(snapshot.shutdown_rd, ASK_TO_READ)
}

impl SmoltcpIface {
    /// Number of the link of this socket, that is opened if it can be.
    pub fn link_of(&mut self, snapshot: &SocketSnapshot) -> Option<usize> {
        let slot = self.socket_slot_by_exo_handle(snapshot.handle).filter(|_| snapshot.kind == SocketKind::Tcp)?;
        if !self.sides[slot].is_open() {
            if snapshot.state != SocketState::Connected {
                return None;
            }
            let handle = self.socket_handles[slot]?;
            let mut sockets = socket_set_for(self.socket_domains[slot]);
            let socket = sockets.get_mut::<tcp::Socket>(handle);
            if !self.sides[slot].open(&LINKS.links[slot], snapshot.handle, socket, memory_of(self.places.of(slot))) {
                return None;
            }
            drop(sockets);
            self.settle(slot);
            self.publish(slot, snapshot);
        }
        Some(slot)
    }

    pub(super) fn is_linked(&self, slot: usize) -> bool {
        self.sides[slot].is_open()
    }

    pub fn settle_socket(&mut self, exo_handle: u32) {
        if let Some(slot) = self.socket_slot_by_exo_handle(exo_handle) {
            self.settle(slot);
        }
    }

    /// Brings the link and the TCP stack together. Says whether the connection is inside the machine.
    pub fn settle(&mut self, slot: usize) -> Option<bool> {
        let handle = self.socket_handles[slot].filter(|_| self.is_linked(slot))?;
        let domain = self.socket_domains[slot];
        let mut sockets = socket_set_for(domain);
        let socket = sockets.get_mut::<tcp::Socket>(handle);
        if self.sides[slot].settle(&LINKS.links[slot], socket, memory_of(self.places.of(slot))).is_err() {
            // It cannot happen, and these bytes would not be the right ones.
            socket.abort();
            self.close_link(slot);
            crate::log_line(format_args!("network_server: connection {slot} ended, its counters are wrong\n"));
        }
        Some(domain.is_inside())
    }

    /// Tells the kernel what has changed. `true` if a program waits for it.
    fn publish(&mut self, slot: usize, snapshot: &SocketSnapshot) -> bool {
        let Some(handle) = self.socket_handles[slot].filter(|_| self.is_linked(slot)) else {
            return false;
        };
        let sockets = socket_set_for(self.socket_domains[slot]);
        let socket = sockets.get::<tcp::Socket>(handle);
        let link = &LINKS.links[slot];
        let has_received = link.set_received(socket.recv_queue());
        let has_changed = link.set_state(reasons(snapshot, socket));
        // Not for each packet that leaves.
        let has_room = (socket.send_capacity() - socket.send_queue()) * 3 >= socket.send_capacity();
        let what = if has_received || has_changed { WAITS_TO_READ } else { 0 } | if has_room || has_changed { WAITS_TO_SEND } else { 0 };
        what != 0 && link.stop_waiting(what)
    }

    /// Brings all the links up to date, and gives to `tell` the sockets that a program waits for.
    pub fn publish_links(&mut self, sockets: &SocketTable, mut tell: impl FnMut(u32)) {
        for slot in 0..SOCKET_STORAGE_LEN {
            if !self.is_linked(slot) {
                continue;
            }
            self.settle(slot);
            let exo_handle = self.sides[slot].handle;
            let Some((_, snapshot)) = sockets.find(exo_handle) else {
                self.close_link(slot);
                continue;
            };
            if self.publish(slot, &snapshot) {
                tell(exo_handle);
            }
        }
    }

    pub(super) fn close_link(&mut self, slot: usize) {
        self.sides[slot].close(&LINKS.links[slot]);
    }

    /// Whether the kernel still copies from or to the memory of this place: nobody else may have it.
    pub(super) fn is_in_use(slot: usize) -> bool {
        LINKS.links[slot].is_busy()
    }
}
