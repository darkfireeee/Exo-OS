//! The calls of programs, one method each.

use core::cell::UnsafeCell;
use core::panic::PanicInfo;

use spin::Mutex;

use buf_pool::{NetBufPool, PACKET_OFFSET};
use dhcp::DhcpAction;
use super::driver_link::DriverLink;
use super::transient_drain::IsolationState;
use protocol::{
    parse_driver_ctrl, parse_net_msg, parse_policy_ctrl, parse_raw_call, recv_raw, register_endpoint, send_rpc_reply,
    send_rpc_reply_with_data, DriverCtrlMsg, MacReplyMsg, NetMsg, NetReply, PacketsMsg,
    NET_CTRL_MAC_REPLY, NET_CTRL_RX_READY,
    NET_DATA_WINDOW_SIZE, NET_FLAG_USE_DATA_WINDOW, NET_INLINE_DATA_MAX, NET_OP_ACCEPT,
    NET_OP_BIND, NET_OP_CLOSE, NET_OP_CONNECT, NET_OP_GETPEERNAME, NET_OP_GETSOCKNAME,
    NET_OP_GETSOCKOPT, NET_OP_HANDSHAKE, NET_OP_LISTEN, NET_OP_OPEN, NET_OP_POLL, NET_OP_RECVFROM,
    NET_OP_RECVMSG, NET_OP_SENDMSG, NET_OP_SENDTO, NET_OP_SETSOCKOPT, NET_OP_SHUTDOWN,
    NET_OP_SOCKETPAIR, RAW_MSG_SIZE,
};
use policy_gate::{PolicyGate, Verdict};
use routing::RouteTable;
use exo_syscall_abi::Ip;
use super::smoltcp_iface::{SmoltcpIface, TcpConnectStatus};
use socket_table::{
    report_no_answer, SocketKind, SocketSnapshot, SocketState, SocketTable, MAX_SOCKETS,
};
use stats::NetStats;
use tcp_store::TcpStateStore;
use super::virtio_device::ExoNetDevice;
use super::{monotonic_ms, policy_gate, smoltcp_iface};
use super::log::debug_write;
use super::service::{NET_DATA_WINDOW, NetworkService, PACKETS_AT_ONCE};

pub(super) const ECONNREFUSED: i64 = -111;
pub(super) const EINPROGRESS: i64 = -115;
const MSG_PEEK: u32 = 0x02;

impl NetworkService {

    pub(super) fn handle_handshake(&self) -> NetReply {
        let my_pid = unsafe { exo_syscall_abi::syscall0(exo_syscall_abi::SYS_GETPID) }.max(0) as u32;
        let window_va = NET_DATA_WINDOW.buf.get() as u64;
        NetReply::ok(0)
            .with_u32(0, my_pid)
            .with_u64(8, window_va)
            .with_u32(16, NET_DATA_WINDOW_SIZE as u32)
            .with_u64(24, &raw const smoltcp_iface::LINKS as u64)
    }

    pub(super) fn handle_poll(&mut self, msg: NetMsg) -> NetReply {
        let snap = match self.sockets.snapshot_owned(msg.sender_pid, msg.fd) {
            Ok(s) => s,
            Err(err) => return NetReply::error(err),
        };
        let (mask, avail) = self.iface.poll_socket(&snap);
        NetReply::ok(0)
            .with_u32(0, mask)
            .with_u32(4, avail)
            .with_u32(8, snap.so_error as u32)
    }

    pub(super) fn handle_socketpair(&mut self, msg: NetMsg) -> NetReply {
        if Self::is_sender_unix_blocked(msg.sender_pid) {
            return NetReply::error(exo_syscall_abi::EACCES);
        }
        let domain = msg.arg1 as u32;
        let ty = msg.arg2 as u32;
        const AF_UNIX: u32 = 1;
        if domain != AF_UNIX {
            return NetReply::error(exo_syscall_abi::EAFNOSUPPORT);
        }
        const SOCK_STREAM_T: u32 = 1;
        const SOCK_DGRAM_T: u32 = 2;
        let kind = match ty & 0x0f {
            SOCK_STREAM_T | SOCK_DGRAM_T => SocketKind::Udp,
            _ => return NetReply::error(exo_syscall_abi::EINVAL),
        };
        let snap_a = match self.sockets.open(msg.sender_pid, kind, SocketKind::is_v6(msg.arg1 as u32)) {
            Ok(s) => s,
            Err(e) => return NetReply::error(e),
        };
        let snap_b = match self.sockets.open(msg.sender_pid, kind, SocketKind::is_v6(msg.arg1 as u32)) {
            Ok(s) => s,
            Err(e) => {
                let _ = self.sockets.close(msg.sender_pid, snap_a.handle);
                return NetReply::error(e);
            }
        };
        let _ = self.iface.register_socket(snap_a.handle, kind);
        let _ = self.iface.register_socket(snap_b.handle, kind);
        let loopback = Ip::LOOPBACK_V4;
        let bound_a = match self.sockets.bind(msg.sender_pid, snap_a.handle, loopback, 0) {
            Ok(s) => s,
            Err(e) => return NetReply::error(e),
        };
        let bound_b = match self.sockets.bind(msg.sender_pid, snap_b.handle, loopback, 0) {
            Ok(s) => s,
            Err(e) => return NetReply::error(e),
        };
        let _ = self
            .sockets
            .connect(msg.sender_pid, snap_a.handle, loopback, bound_b.local_port);
        let _ = self
            .sockets
            .connect(msg.sender_pid, snap_b.handle, loopback, bound_a.local_port);
        let mut reply = NetReply::ok(0);
        reply.payload[0..4].copy_from_slice(&snap_a.handle.to_le_bytes());
        reply.payload[4..8].copy_from_slice(&snap_b.handle.to_le_bytes());
        reply
    }

    fn require_route(&mut self, remote_addr: Ip) -> Result<(), i64> {
        if remote_addr.is_any() || remote_addr.is_loopback() {
            return Ok(());
        }
        let is_known = match remote_addr.as_v4() {
            Some(v4) => self.routes.lookup(v4).is_some(),
            None => self.iface.reaches_ipv6(remote_addr),
        };
        if !is_known {
            return Err(exo_syscall_abi::ENETUNREACH);
        }
        if self.driver.probe_hardware_now(&self.pool) {
            return Ok(());
        }
        if !self.reported_no_hardware_route {
            debug_write(b"network_server: no hardware route\n");
            self.reported_no_hardware_route = true;
        }
        Err(exo_syscall_abi::ENETDOWN)
    }

    pub(super) fn handle_open(&mut self, msg: NetMsg) -> NetReply {
        if Self::is_sender_inet_blocked(msg.sender_pid) {
            return NetReply::error(exo_syscall_abi::EACCES);
        }
        let caller_class = exo_syscall_abi::peer_service_class(msg.sender_pid);
        let kind = match SocketKind::from_domain_type_for_service(
            msg.arg1 as u32,
            msg.arg2 as u32,
            msg.arg3,
            msg.sender_pid,
            caller_class,
        ) {
            Ok(kind) => kind,
            Err(err) => return NetReply::error(err),
        };
        match self.sockets.open(msg.sender_pid, kind, SocketKind::is_v6(msg.arg1 as u32)) {
            Ok(snapshot) => match self.iface.register_socket(snapshot.handle, kind) {
                Ok(()) => socket_reply(0, &snapshot),
                Err(err) => {
                    let _ = self.sockets.close(msg.sender_pid, snapshot.handle);
                    NetReply::error(err)
                }
            },
            Err(err) => NetReply::error(err),
        }
    }

    pub(super) fn handle_bind(&mut self, msg: NetMsg) -> NetReply {
        if Self::is_sender_inet_blocked(msg.sender_pid) {
            return NetReply::error(exo_syscall_abi::EACCES);
        }
        self.iface.ensure_interface(&mut self.device, &self.pool);
        match self
            .sockets
            .bind(msg.sender_pid, msg.fd, msg.addr, msg.arg2 as u16)
        {
            Ok(snapshot) => {
                self.iface.apply_socket_state(&snapshot);
                self.iface.apply_socket_options(&snapshot);
                socket_reply(0, &snapshot)
            }
            Err(err) => NetReply::error(err),
        }
    }

    pub(super) fn handle_connect(&mut self, msg: NetMsg) -> NetReply {
        if Self::is_sender_inet_blocked(msg.sender_pid) {
            return NetReply::error(exo_syscall_abi::EACCES);
        }
        // As Linux does: nobody in particular is this machine.
        let remote_addr = match msg.addr {
            Ip::ANY => Ip::LOOPBACK_V6,
            Ip::ANY_V4 => Ip::LOOPBACK_V4,
            addr => addr,
        };
        let remote_port = msg.arg2 as u16;
        let nonblock = (msg.arg4 & 1) != 0;

        let kind = match self.sockets.snapshot_owned(msg.sender_pid, msg.fd) {
            Ok(s) => s.kind,
            Err(err) => return NetReply::error(err),
        };
        if let Err(err) = self.policy_check(
            &msg,
            remote_addr,
            remote_port,
            policy_gate::proto_of(kind),
            exo_syscall_abi::ADMIT_KIND_CONNECT,
        ) {
            return NetReply::error(err);
        }
        if let Err(err) = self.require_route(remote_addr) {
            return NetReply::error(err);
        }
        self.iface.ensure_interface(&mut self.device, &self.pool);
        let (iface, ticks) = (&self.iface, self.ticks);
        match self
            .sockets
            .connect_at_tick(msg.sender_pid, msg.fd, remote_addr, remote_port, ticks, |port| iface.port_is_closing(port))
        {
            Ok(snapshot) => {
                if snapshot.kind != SocketKind::Tcp {
                    self.iface.apply_socket_state(&snapshot);
                    self.iface.apply_socket_options(&snapshot);
                    return socket_reply(0, &snapshot);
                }
                if snapshot.state == SocketState::Connected {
                    return socket_reply(0, &snapshot);
                }
                self.iface.apply_socket_state(&snapshot);
                self.iface.apply_socket_options(&snapshot);

                // Pump loopback immediately (3-way handshake on 127.0.0.1 completes synchronously)
                // or flush SYN egress to hardware NIC.
                if remote_addr.is_loopback() {
                    let _ = self.iface.poll_loopback();
                } else {
                    let _ = self.iface.poll_egress(&mut self.device, &self.pool);
                    self.driver.flush(&mut self.device, &self.pool, false);
                }

                match self.iface.tcp_connect_status(&snapshot) {
                    TcpConnectStatus::Established => {
                        match self.sockets.complete_tcp_connect(msg.sender_pid, msg.fd) {
                            Ok(connected) => socket_reply(0, &connected),
                            Err(err) => NetReply::error(err),
                        }
                    }
                    TcpConnectStatus::Failed => {
                        self.sockets
                            .fail_tcp_connect_by_handle(snapshot.handle, (-ECONNREFUSED) as i32);
                        NetReply::error(ECONNREFUSED)
                    }
                    TcpConnectStatus::Pending => {
                        if nonblock {
                            NetReply::error(EINPROGRESS)
                        } else {
                            NetReply::error(exo_syscall_abi::EAGAIN)
                        }
                    }
                }
            }
            Err(err) => NetReply::error(err),
        }
    }

    pub(super) fn handle_listen(&mut self, msg: NetMsg) -> NetReply {
        let (kind, local_addr, local_port) = match self.sockets.snapshot_owned(msg.sender_pid, msg.fd) {
            Ok(s) => (s.kind, s.local_addr, s.local_port),
            Err(err) => return NetReply::error(err),
        };
        if !local_addr.is_loopback() {
            if let Err(err) = self.policy_check(
                &msg,
                Ip::ANY,
                local_port,
                policy_gate::proto_of(kind),
                exo_syscall_abi::ADMIT_KIND_LISTEN,
            ) {
                return NetReply::error(err);
            }
        }
        self.iface.ensure_interface(&mut self.device, &self.pool);
        match self.sockets.listen(msg.sender_pid, msg.fd, msg.arg1 as u32) {
            Ok(snapshot) => {
                self.iface.apply_socket_state(&snapshot);
                socket_reply(0, &snapshot)
            }
            Err(err) => NetReply::error(err),
        }
    }

    pub(super) fn handle_accept(&mut self, msg: NetMsg) -> NetReply {
        let listener = match self.sockets.snapshot_owned(msg.sender_pid, msg.fd) {
            Ok(s) => s,
            Err(err) => return NetReply::error(err),
        };
        if listener.kind != SocketKind::Tcp || listener.state != SocketState::Listening {
            return NetReply::error(exo_syscall_abi::EINVAL);
        }
        if !self.iface.has_acceptable_connection(listener.handle) {
            return NetReply::error(exo_syscall_abi::EAGAIN);
        }
        // Allocate child handle in SocketTable, transfer established smoltcp slot to it.
        let child = match self.sockets.open_accepted(&listener) {
            Ok(s) => s,
            Err(err) => return NetReply::error(err),
        };
        let (local_addr, local_port, remote_addr, remote_port) =
            match self.iface.accept_ready_connection(listener.handle, child.handle) {
                Ok(eps) => eps,
                Err(err) => {
                    let _ = self.sockets.close(msg.sender_pid, child.handle);
                    return NetReply::error(err);
                }
            };
        match self.sockets.update_endpoints(
            msg.sender_pid,
            child.handle,
            local_addr,
            local_port,
            remote_addr,
            remote_port,
        ) {
            Ok(updated) => NetReply::socket(updated.handle as i64, updated.handle, remote_addr, remote_port),
            Err(err) => {
                self.iface.unregister_socket(child.handle);
                let _ = self.sockets.close(msg.sender_pid, child.handle);
                NetReply::error(err)
            }
        }
    }

    pub(super) fn handle_sendto_data(&mut self, msg: NetMsg, inline_data: &[u8]) -> NetReply {
        if Self::is_sender_inet_blocked(msg.sender_pid) {
            return NetReply::error(exo_syscall_abi::EACCES);
        }
        let use_window = (msg.arg4 & NET_FLAG_USE_DATA_WINDOW) != 0;
        let len = msg.arg1.min(u32::MAX as u64) as usize;
        if use_window {
            if len > NET_DATA_WINDOW_SIZE {
                return NetReply::error(exo_syscall_abi::EMSGSIZE);
            }
        } else if !inline_data.is_empty() && inline_data.len() != len {
            return NetReply::error(exo_syscall_abi::EINVAL);
        }

        let target_addr = if !msg.addr.is_any() {
            // Explicit destination: checked here. A connected socket was checked at `connect`.
            let kind = match self.sockets.snapshot_owned(msg.sender_pid, msg.fd) {
                Ok(s) => s.kind,
                Err(err) => return NetReply::error(err),
            };
            if let Err(err) = self.policy_check(
                &msg,
                msg.addr,
                msg.arg3 as u16,
                policy_gate::proto_of(kind),
                exo_syscall_abi::ADMIT_KIND_CONNECT,
            ) {
                return NetReply::error(err);
            }
            msg.addr
        } else {
            match self.sockets.snapshot_owned(msg.sender_pid, msg.fd) {
                Ok(snapshot) => snapshot.remote_addr,
                Err(err) => return NetReply::error(err),
            }
        };
        if let Err(err) = self.require_route(target_addr) {
            return NetReply::error(err);
        }
        let snapshot = match self.sockets.send_to(
            msg.sender_pid,
            msg.fd,
            len as u32,
            msg.addr,
            msg.arg3 as u16,
        ) {
            Ok(snapshot) => snapshot,
            Err(err) => return NetReply::error(err),
        };
        self.iface.ensure_interface(&mut self.device, &self.pool);
        self.iface.apply_socket_state(&snapshot);

        // SAFETY: `NET_DATA_WINDOW` is owned by network_server and serialized with Ring 0 `NET_DATA_LOCK`.
        let data: &[u8] = if use_window {
            unsafe { &(&*NET_DATA_WINDOW.buf.get())[..len] }
        } else {
            inline_data
        };

        let sent_len = if !data.is_empty() {
            match self.iface.send_socket_data(&snapshot, data) {
                Ok(sent) => {
                    self.stats.note_tx(sent as u64);
                    sent
                }
                Err(err) => return NetReply::error(err),
            }
        } else {
            0
        };

        if snapshot.remote_addr.is_loopback() {
            let _ = self.iface.poll_loopback();
        } else {
            let only_arp_sent = self.iface.poll_egress(&mut self.device, &self.pool);
            self.driver.flush(&mut self.device, &self.pool, false);
            if only_arp_sent
                && snapshot.kind != SocketKind::Tcp
                && !data.is_empty()
                && data.len() <= NET_INLINE_DATA_MAX
            {
                self.pending_arp.active = true;
                self.pending_arp.snapshot = snapshot;
                self.pending_arp.len = data.len();
                self.pending_arp.data[..data.len()].copy_from_slice(data);
            }
        }
        socket_reply(sent_len as i64, &snapshot)
    }

    pub(super) fn handle_recvfrom_data(
        &mut self,
        msg: NetMsg,
    ) -> (NetReply, [u8; NET_INLINE_DATA_MAX], usize) {
        let mut inline_out = [0u8; NET_INLINE_DATA_MAX];
        let use_window = (msg.arg3 & NET_FLAG_USE_DATA_WINDOW) != 0;
        let peek = (msg.arg3 & MSG_PEEK) != 0;

        let _ = self.iface.poll_loopback();
        let mut polls = 0usize;
        while self.iface.poll_one(&mut self.device, &self.pool) {
            polls += 1;
            if polls >= PACKETS_AT_ONCE {
                break;
            }
        }
        if polls > 0 && self.pending_arp.active {
            let snap = self.pending_arp.snapshot;
            let plen = self.pending_arp.len;
            let mut pbuf = [0u8; NET_INLINE_DATA_MAX];
            pbuf[..plen].copy_from_slice(&self.pending_arp.data[..plen]);
            self.pending_arp.active = false;
            let _ = self.iface.send_socket_data(&snap, &pbuf[..plen]);
            let _ = self.iface.poll_egress(&mut self.device, &self.pool);
            self.driver.flush(&mut self.device, &self.pool, false);
        }

        let before = match self.sockets.snapshot_owned(msg.sender_pid, msg.fd) {
            Ok(snapshot) => snapshot,
            Err(err) => return (NetReply::error(err), inline_out, 0),
        };
        let max_cap = if use_window {
            NET_DATA_WINDOW_SIZE
        } else {
            NET_INLINE_DATA_MAX
        };
        let budget = (msg.arg1 as usize).min(max_cap);
        if budget == 0 {
            return (socket_reply(0, &before), inline_out, 0);
        }
        let (mut subjects, mut now) = ([msg.subject, 0], 0);
        if before.kind == SocketKind::Udp && before.remote_port == 0 {
            now = monotonic_ms();
            subjects[1] = match exo_syscall_abi::peer_service_class(msg.sender_pid) {
                exo_syscall_abi::SVC_UNKNOWN => 0,
                class => exo_syscall_abi::subject_from_class(class),
            };
        }

        let mut dropped = 0;
        let (delivered, peer_addr, peer_port) = loop {
            let mut receive = |peek| {
                if use_window {
                    // SAFETY: serialized under NETWORK_SERVICE and Ring 0 `NET_DATA_LOCK`.
                    let win = unsafe { core::slice::from_raw_parts_mut(NET_DATA_WINDOW.buf.get().cast::<u8>(), budget) };
                    self.iface.recv_socket_data(&before, win, peek)
                } else {
                    self.iface.recv_socket_data(&before, &mut inline_out[..budget], peek)
                }
            };
            let (size, from, from_port) = match receive(peek) {
                Ok(result) => result,
                Err(err) => return (NetReply::error(err), [0; NET_INLINE_DATA_MAX], 0),
            };
            // A connected socket was checked at `connect`, and only hears that peer.
            if before.kind != SocketKind::Udp || before.remote_port != 0 || self.policy.may_hear(&subjects, before.local_port, from, from_port, now) {
                break (size, from, from_port);
            }
            if peek {
                let _ = receive(false);
            }
            dropped += 1;
            if dropped >= PACKETS_AT_ONCE {
                return (NetReply::error(exo_syscall_abi::EAGAIN), [0; NET_INLINE_DATA_MAX], 0);
            }
        };
        let snapshot = if !peek {
            match self
                .sockets
                .record_recv(msg.sender_pid, msg.fd, delivered as u32)
            {
                Ok(snapshot) => snapshot,
                Err(err) => return (NetReply::error(err), inline_out, 0),
            }
        } else {
            before
        };

        // Pump loopback ACKs / window updates right after draining TCP RX buffer!
        if delivered > 0 && snapshot.remote_addr.is_loopback() {
            let _ = self.iface.poll_loopback();
        }

        let mut reply = socket_reply(delivered as i64, &snapshot);
        if !peer_addr.is_any() {
            reply = NetReply::socket(delivered as i64, snapshot.handle, peer_addr, peer_port);
        }
        let inline_len = if use_window { 0 } else { delivered };
        (reply, inline_out, inline_len)
    }

    pub(super) fn handle_shutdown(&mut self, msg: NetMsg) -> NetReply {
        let how = msg.arg1 as u32;
        match self.sockets.shutdown_how(msg.sender_pid, msg.fd, how) {
            Ok(snapshot) => {
                self.iface
                    .shutdown_tcp(&snapshot, how, &mut self.device, &self.pool);
                self.driver.flush(&mut self.device, &self.pool, false);
                socket_reply(0, &snapshot)
            }
            Err(err) => NetReply::error(err),
        }
    }

    pub(super) fn handle_getsockname(&mut self, msg: NetMsg) -> NetReply {
        match self.sockets.snapshot_owned(msg.sender_pid, msg.fd) {
            Ok(snapshot) => {
                let local_addr = if snapshot.local_addr.is_any() && snapshot.state == SocketState::Connected {
                    self.iface.source_for(snapshot.remote_addr)
                } else {
                    snapshot.local_addr
                };
                NetReply::socket(0, snapshot.handle, local_addr, snapshot.local_port)
            }
            Err(err) => NetReply::error(err),
        }
    }

    pub(super) fn handle_getpeername(&mut self, msg: NetMsg) -> NetReply {
        match self.sockets.snapshot_owned(msg.sender_pid, msg.fd) {
            Ok(snapshot)
                if !snapshot.remote_addr.is_any()
                    && (snapshot.remote_port != 0 || snapshot.kind == SocketKind::Raw) =>
            {
                NetReply::socket(0, snapshot.handle, snapshot.remote_addr, snapshot.remote_port)
            }
            Ok(_) => NetReply::error(exo_syscall_abi::ENOTCONN),
            Err(err) => NetReply::error(err),
        }
    }

    pub(super) fn handle_setsockopt(&mut self, msg: NetMsg, optval: &[u8]) -> NetReply {
        let level = msg.arg1 as i32;
        let optname = msg.arg2 as i32;
        match self
            .sockets
            .set_option(msg.sender_pid, msg.fd, level, optname, optval)
        {
            Ok(snapshot) => {
                self.iface.apply_socket_options(&snapshot);
                socket_reply(0, &snapshot)
            }
            Err(err) => NetReply::error(err),
        }
    }

    pub(super) fn handle_getsockopt(&mut self, msg: NetMsg) -> NetReply {
        let level = msg.arg1 as i32;
        let optname = msg.arg2 as i32;
        match self
            .sockets
            .get_option(msg.sender_pid, msg.fd, level, optname)
        {
            Ok((_, val_bytes, val_len)) => {
                let mut reply = NetReply::ok(0).with_u32(8, val_len as u32);
                reply.payload[..8].copy_from_slice(&val_bytes);
                reply
            }
            Err(err) => NetReply::error(err),
        }
    }

    pub(super) fn handle_close(&mut self, msg: NetMsg) -> NetReply {
        match self.sockets.close(msg.sender_pid, msg.fd) {
            Ok(snapshot) => {
                self.iface
                    .close_socket_graceful(&snapshot, &mut self.device, &self.pool);
                self.driver.flush(&mut self.device, &self.pool, false);
                socket_reply(0, &snapshot)
            }
            Err(err) => NetReply::error(err),
        }
    }
}

/// About its peer, or itself if it has none.
fn socket_reply(status: i64, snapshot: &SocketSnapshot) -> NetReply {
    let (addr, port) = if snapshot.remote_addr.is_any() {
        (snapshot.local_addr, snapshot.local_port)
    } else {
        (snapshot.remote_addr, snapshot.remote_port)
    };
    NetReply::socket(status, snapshot.handle, addr, port)
}
