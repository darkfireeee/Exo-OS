//! The server: its start, its turn, what it hands out.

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
use super::{dhcp, monotonic_ms, ndp, routing, smoltcp_iface, stats, tcp_store, watched};
use super::calls::{ECONNREFUSED, EINPROGRESS};
use super::log::{debug_errno, debug_write, log_line};
use super::policy::POLICY_LOG_BURST;
use super::settings::{
    DEFAULT_DNS, DEFAULT_GATEWAY, configured_ipv4, seed_default_resolv_conf, write_resolv_conf,
};

const CONNECT_TIMEOUT_TICKS: u64 = 500; // ~10s at 20ms recv timeout
/// Packets looked at before anything else is done.
pub(super) const PACKETS_AT_ONCE: usize = 64;

/// 4 KiB-aligned 64 KiB kernel-mediated data transfer window (owned by network_server).
/// Ring 0 `net_bridge` copies caller payload into/out of this window under a mutex,
/// avoiding the 128-byte inline IPC cap without exposing client address spaces to Ring 1.
#[repr(C, align(4096))]
pub(super) struct AlignedDataWindow {
    pub(super) buf: UnsafeCell<[u8; NET_DATA_WINDOW_SIZE]>,
}

// SAFETY: Accessed sequentially by network_server's single service loop (under NETWORK_SERVICE)
// and mediated by Ring 0 `net_bridge` while serialized by `NET_DATA_LOCK`.
unsafe impl Sync for AlignedDataWindow {}

pub(super) static NET_DATA_WINDOW: AlignedDataWindow = AlignedDataWindow {
    buf: UnsafeCell::new([0u8; NET_DATA_WINDOW_SIZE]),
};

#[derive(Clone, Copy)]
pub(super) struct PendingArpPacket {
    pub(super) active: bool,
    pub(super) snapshot: SocketSnapshot,
    pub(super) data: [u8; NET_INLINE_DATA_MAX],
    pub(super) len: usize,
}

impl PendingArpPacket {
    const fn empty() -> Self {
        Self {
            active: false,
            snapshot: SocketSnapshot::empty(),
            data: [0u8; NET_INLINE_DATA_MAX],
            len: 0,
        }
    }
}

pub(super) struct NetworkService {
    pub(super) sockets: SocketTable,
    pub(super) pool: NetBufPool,
    pub(super) driver: DriverLink,
    pub(super) device: ExoNetDevice,
    pub(super) iface: SmoltcpIface,
    pub(super) watched: watched::Watched,
    /// The kernel has refused to wake the programs: it is said once.
    is_unheard: bool,
    pub(super) routes: RouteTable,
    pub(super) dhcp: dhcp::DhcpClient,
    dhcp_last_tx_tick: u64,
    pub(super) stats: NetStats,
    pub(super) tcp_store: TcpStateStore,
    isolation: IsolationState,
    bootstrapped: bool,
    pub(super) ticks: u64,
    last_tick_ms: u64,
    unsupported_msg_ops: u64,
    pub(super) reported_no_hardware_route: bool,
    pub(super) pending_arp: PendingArpPacket,
    /// Network policy admissions installed by `net_policy_server` (phase 4).
    pub(super) policy: PolicyGate,
    /// Rate limit for policy refusal reports (refilled once per second).
    pub(super) policy_log_budget: u32,
    pub(super) policy_log_refill_ms: u64,
    /// Last refusal logged (pid, ip, port, ms): a retried connect is logged once.
    pub(super) policy_log_last: (u32, Ip, u16, u64),
    /// Given by the server of the network, not guessed.
    has_lease: bool,
    dns_v4: u32,
}

impl NetworkService {
    pub(super) const fn new() -> Self {
        Self {
            sockets: SocketTable::new(),
            pool: NetBufPool::empty(),
            driver: DriverLink::empty(),
            device: ExoNetDevice::new(),
            iface: SmoltcpIface::empty(),
            watched: watched::Watched::new(),
            is_unheard: false,
            routes: RouteTable::new(),
            dhcp: dhcp::DhcpClient::new(),
            dhcp_last_tx_tick: 0,
            stats: NetStats::new(),
            tcp_store: TcpStateStore::new_empty(),
            isolation: IsolationState::new(),
            bootstrapped: false,
            ticks: 0,
            last_tick_ms: 0,
            unsupported_msg_ops: 0,
            reported_no_hardware_route: false,
            pending_arp: PendingArpPacket::empty(),
            policy: PolicyGate::new(),
            policy_log_budget: POLICY_LOG_BURST,
            policy_log_refill_ms: 0,
            policy_log_last: (0, Ip::ANY, 0, 0),
            has_lease: false,
            dns_v4: 0,
        }
    }

    pub(super) fn bootstrap(&mut self) {
        if self.bootstrapped {
            return;
        }
        // Demand-fault and zero every page of NET_DATA_WINDOW so all its PTEs are present & writable.
        unsafe {
            let win = &mut *NET_DATA_WINDOW.buf.get();
            let mut off = 0usize;
            while off < win.len() {
                core::ptr::write_volatile(&mut win[off], 0);
                off += 4096;
            }
        }

        self.pool = match NetBufPool::init(PACKET_OFFSET) {
            Ok(pool) => {
                debug_write(b"network_server: pool ready\n");
                pool
            }
            Err(err) => {
                debug_errno(b"network_server: pool dma errno ", err);
                NetBufPool::empty()
            }
        };
        self.driver = DriverLink::connect_net_driver(&self.pool);
        let (ip, prefix_len) = configured_ipv4();
        self.routes.clear();
        let _ = self.routes.add(0x7f00_0000, 8, 0, 0);
        let on_link = ip & routing::mask(prefix_len);
        let _ = self.routes.add(on_link, prefix_len, 0, 1);
        let _ = self.routes.add(0, 0, DEFAULT_GATEWAY, 10);
        self.dhcp.configure_mac(self.driver.mac());
        self.dhcp.start(ip);
        self.iface = SmoltcpIface::init(self.driver.mac(), ip, prefix_len);
        self.iface.ensure_loopback();
        // Ensure /etc/resolv.conf exists with QEMU SLIRP DNS default until DHCP overrides it.
        seed_default_resolv_conf(DEFAULT_DNS);
        let phoenix =
            unsafe { exo_syscall_abi::syscall0(exo_syscall_abi::SYS_EXO_PHOENIX_STATE_GET) };
        if phoenix == exo_syscall_abi::ExoPhoenixStateWire::Normal.as_syscall_arg() as i64 {
            self.isolation.restore();
        }
        self.bootstrapped = true;
    }

    /// [`Self::tick`], if there has been none for a while: questions that change nothing must not stop the clocks of
    /// the connections, whatever their number.
    pub(super) fn tick_if_late(&mut self) {
        const LATE_MS: u64 = 5;
        if monotonic_ms().saturating_sub(self.last_tick_ms) >= LATE_MS {
            self.tick();
        }
    }

    pub(super) fn tick(&mut self) {
        self.work();
        self.tell_ready();
    }

    /// Wakes the programs that wait for a socket that has changed.
    fn tell_ready(&mut self) {
        const _: () = assert!(MAX_SOCKETS <= exo_syscall_abi::NET_READY_MAX);
        let mut handles = [0u32; MAX_SOCKETS];
        let mut count = 0;
        let now = |handle| self.sockets.find(handle).map(|(_, snapshot)| self.iface.state_worth_waking(&snapshot));
        let mut tell = |handle| {
            if !handles[..count].contains(&handle) {
                handles[count] = handle;
                count += 1;
            }
        };
        self.watched.take_new(now, &mut tell);
        self.iface.publish_links(&self.sockets, &mut tell);
        if count != 0 {
            // SAFETY: the kernel reads `count` numbers.
            let answer = unsafe { exo_syscall_abi::syscall2(exo_syscall_abi::SYS_NET_READY, handles.as_ptr() as u64, count as u64) };
            if answer < 0 && !self.is_unheard {
                self.is_unheard = true;
                debug_errno(b"network_server: the programs wait too long, net_ready says ", answer);
            }
        }
    }

    fn work(&mut self) {
        self.last_tick_ms = monotonic_ms();
        // Of 20 ms each, whatever the number of messages.
        self.ticks = (self.last_tick_ms / 20).max(1);
        // Always pump loopback interface first (even without hardware NIC).
        let _ = self.iface.poll_loopback();
        self.iface.end_closed();
        self.iface.refresh_listeners();
        self.advance_connecting_sockets();

        self.driver.follow_driver(&mut self.device, &self.pool);
        self.driver.ensure_connected(&self.pool);
        if !self.driver.hardware_ready() {
            self.driver.flush(&mut self.device, &self.pool, true);
            return;
        }

        let mut polls = 0usize;
        while self.iface.poll_one(&mut self.device, &self.pool) {
            polls += 1;
            if polls >= PACKETS_AT_ONCE {
                break;
            }
        }
        if polls > 0 && self.pending_arp.active {
            let snap = self.pending_arp.snapshot;
            let len = self.pending_arp.len;
            let mut buf = [0u8; NET_INLINE_DATA_MAX];
            buf[..len].copy_from_slice(&self.pending_arp.data[..len]);
            self.pending_arp.active = false;
            let _ = self.iface.send_socket_data(&snap, &buf[..len]);
        }
        self.poll_dhcp();
        self.poll_ipv6();
        let _ = self.iface.poll_egress(&mut self.device, &self.pool);
        self.driver.flush(&mut self.device, &self.pool, false);
        self.advance_connecting_sockets();
    }

    fn advance_connecting_sockets(&mut self) {
        let mut connecting = [(SocketSnapshot::empty(), 0u64); MAX_SOCKETS];
        let count = self.sockets.connecting_sockets(&mut connecting);
        for i in 0..count {
            let (snap, started) = connecting[i];
            match self.iface.tcp_connect_status(&snap) {
                TcpConnectStatus::Established => {
                    self.sockets.complete_tcp_connect_by_handle(snap.handle);
                }
                TcpConnectStatus::Failed => {
                    self.sockets
                        .fail_tcp_connect_by_handle(snap.handle, (-ECONNREFUSED) as i32);
                }
                TcpConnectStatus::Pending => {
                    if self.ticks.saturating_sub(started) >= CONNECT_TIMEOUT_TICKS {
                        self.sockets
                            .fail_tcp_connect_by_handle(snap.handle, (-exo_syscall_abi::ETIMEDOUT) as i32);
                    }
                }
            }
        }
    }

    fn poll_dhcp(&mut self) {
        let mut pkt = [0u8; 576];
        let now_ms = self.ticks.saturating_mul(20);
        // Ingest any incoming DHCP OFFER / ACK packet.
        while let Some(n) = self.iface.dhcp_recv(&mut pkt) {
            if let Some(lease) = self.dhcp.ingest(&pkt[..n], now_ms) {
                let gw = if lease.gateway != 0 {
                    lease.gateway
                } else {
                    DEFAULT_GATEWAY
                };
                self.iface.reconfigure_ipv4(lease.ip, lease.prefix_len, gw);
                self.routes.clear();
                let _ = self.routes.add(0x7f00_0000, 8, 0, 0);
                let on_link = lease.ip & routing::mask(lease.prefix_len);
                let _ = self.routes.add(on_link, lease.prefix_len, 0, 1);
                let _ = self.routes.add(0, 0, gw, 10);
                self.has_lease = true;
                if lease.dns != 0 {
                    self.dns_v4 = lease.dns;
                    self.write_name_servers();
                }
            }
        }
        // Transmit DISCOVER / REQUEST / RENEW periodically without flooding.
        if self.ticks.saturating_sub(self.dhcp_last_tx_tick) < 50 && self.dhcp_last_tx_tick != 0 {
            return;
        }
        let action = self.dhcp.poll(now_ms);
        let len_opt = match action {
            DhcpAction::Discover => self.dhcp.build_discover(&mut pkt),
            DhcpAction::Request | DhcpAction::Renew => self.dhcp.build_request(&mut pkt),
            DhcpAction::None => None,
        };
        if let Some(len) = len_opt {
            if self.iface.dhcp_send(&pkt[..len]) {
                self.dhcp_last_tx_tick = self.ticks;
            }
        }
    }

    /// Addresses and routes of IPv6, that the routers of the link announce.
    fn poll_ipv6(&mut self) {
        const DHCP_HAS_FAILED_TICKS: u64 = 10_000 / 20;
        if self.iface.poll_ipv6() {
            self.write_name_servers();
            let addresses = self.iface.ipv6().into_iter().flat_map(|ipv6| ipv6.addresses(monotonic_ms()));
            for (ip, _) in addresses.filter(|(ip, _)| !ip.is_link_local()) {
                log_line(format_args!("network_server: IPv6 address {ip}\n"));
            }
        }
        if !self.has_lease && self.ticks > DHCP_HAS_FAILED_TICKS && self.iface.drop_ipv4_guess() {
            self.routes.clear();
            let _ = self.routes.add(0x7f00_0000, 8, 0, 0);
            debug_write(b"network_server: no IPv4 on this network\n");
        }
    }

    fn write_name_servers(&self) {
        let v4 = (self.dns_v4 != 0).then(|| Ip::v4(self.dns_v4));
        write_resolv_conf(v4.into_iter().chain(self.iface.ipv6().into_iter().flat_map(ndp::Autoconf::name_servers)));
    }

    /// Nothing happens now: the driver gets all that it is owed.
    pub(super) fn flush_all(&mut self) {
        self.driver.flush(&mut self.device, &self.pool, true);
    }

    pub(super) fn handle_driver_ctrl(&mut self, ctrl: DriverCtrlMsg) {
        if !self.driver.is_driver(ctrl.sender_pid) {
            return;
        }
        match ctrl.msg_type {
            NET_CTRL_MAC_REPLY => {
                if ctrl.payload.len() >= core::mem::size_of::<MacReplyMsg>() {
                    let msg = unsafe {
                        core::ptr::read_unaligned(ctrl.payload.as_ptr() as *const MacReplyMsg)
                    };
                    if msg.opcode == NET_CTRL_MAC_REPLY {
                        self.driver.set_mac(msg.mac);
                        self.dhcp.configure_mac(msg.mac);
                        self.iface.set_mac(msg.mac);
                        debug_write(b"network_server: mac ready\n");
                    }
                }
            }
            NET_CTRL_RX_READY => {
                const _: () = assert!(size_of::<PacketsMsg>() <= exo_syscall_abi::IPC_INLINE_PAYLOAD_SIZE);
                // SAFETY: plain numbers, that fit in the payload.
                let message = unsafe { ctrl.payload.as_ptr().cast::<PacketsMsg>().read_unaligned() };
                if message.opcode != NET_CTRL_RX_READY {
                    return;
                }
                for packet in message.packets() {
                    if self.device.push_rx_from_driver(packet.buffer, packet.len) {
                        self.stats.note_rx(packet.len as u64);
                    } else {
                        self.stats.note_rx_drop();
                    }
                }
                message.free().iter().for_each(|&buffer| self.pool.tx_return(buffer));
            }
            _ => {}
        }
    }

    /// Whether more packets can be taken from the driver before those that have come are looked at: [`Self::work`]
    /// looks at `PACKETS_AT_ONCE`.
    pub(super) fn has_room_for_packets(&self) -> bool {
        self.device.rx_depth() + PacketsMsg::PACKETS <= PACKETS_AT_ONCE
    }

    fn dispatch(&mut self, msg: NetMsg, data: &[u8]) -> NetReply {
        match msg.opcode {
            NET_OP_HANDSHAKE => self.handle_handshake(),
            NET_OP_POLL => self.handle_poll(msg),
            NET_OP_OPEN => self.handle_open(msg),
            NET_OP_BIND => self.handle_bind(msg),
            NET_OP_CONNECT => self.handle_connect(msg),
            NET_OP_LISTEN => self.handle_listen(msg),
            NET_OP_ACCEPT => self.handle_accept(msg),
            NET_OP_SENDTO => self.handle_sendto_data(msg, data),
            NET_OP_SENDMSG => self.handle_sendto_data(msg, data),
            NET_OP_RECVFROM => self.handle_recvfrom_data(msg).0,
            NET_OP_SHUTDOWN => self.handle_shutdown(msg),
            NET_OP_GETSOCKNAME => self.handle_getsockname(msg),
            NET_OP_GETPEERNAME => self.handle_getpeername(msg),
            NET_OP_SOCKETPAIR => self.handle_socketpair(msg),
            NET_OP_SETSOCKOPT => self.handle_setsockopt(msg, data),
            NET_OP_GETSOCKOPT => self.handle_getsockopt(msg),
            NET_OP_CLOSE => self.handle_close(msg),
            _ => NetReply::error(exo_syscall_abi::EINVAL),
        }
    }

    /// Does what the kernel asks for by the links, without any message.
    pub(super) fn serve_links(&mut self) {
        let (mut inside, mut outside) = (false, false);
        for number in smoltcp_iface::LINKS.bells.answer() {
            match self.iface.settle(number) {
                Some(is_inside) if is_inside => inside = true,
                Some(_) => outside = true,
                None => {}
            }
        }
        if inside {
            let _ = self.iface.poll_loopback();
        }
        if outside {
            let _ = self.iface.poll_egress(&mut self.device, &self.pool);
            self.driver.flush(&mut self.device, &self.pool, false);
        }
        if inside || outside {
            self.tell_ready();
        }
    }

    /// Answers a program. What it asked for goes on in [`Self::after_answer`], once it has its answer.
    pub(super) fn dispatch_raw_call(&mut self, payload: &[u8]) -> (NetReply, [u8; NET_INLINE_DATA_MAX], usize) {
        let Some(msg) = parse_net_msg(payload) else {
            return (NetReply::error(exo_syscall_abi::EINVAL), [0; NET_INLINE_DATA_MAX], 0);
        };
        // What programs have written before asking comes first.
        self.iface.settle_socket(msg.fd);
        let (mut reply, data, size) = self.dispatch_with_data(msg, payload);
        let handle = match msg.opcode {
            NET_OP_ACCEPT if reply.status >= 0 => reply.status as u32,
            NET_OP_CONNECT | NET_OP_SENDTO | NET_OP_RECVFROM | NET_OP_POLL => msg.fd,
            _ => return (reply, data, size),
        };
        if let Some(number) = self.sockets.find(handle).and_then(|(_, snapshot)| self.iface.link_of(&snapshot)) {
            reply = reply.with_link(number);
        }
        (reply, data, size)
    }

    fn dispatch_with_data(&mut self, msg: NetMsg, payload: &[u8]) -> (NetReply, [u8; NET_INLINE_DATA_MAX], usize) {
        let nothing = [0; NET_INLINE_DATA_MAX];
        let data = payload.get(core::mem::size_of::<NetMsg>()..).unwrap_or(&[]);
        match msg.opcode {
            NET_OP_RECVFROM | NET_OP_RECVMSG => {
                self.tick_if_late();
                self.handle_recvfrom_data(msg)
            }
            NET_OP_POLL | NET_OP_ACCEPT => {
                self.tick_if_late();
                (self.dispatch(msg, data), nothing, 0)
            }
            _ => (self.dispatch(msg, data), nothing, 0),
        }
    }

    /// Sends, and does all that the last request needs. The program has its answer, and may already run.
    pub(super) fn after_answer(&mut self, payload: &[u8], status: i64) {
        let msg = parse_net_msg(payload);
        // The program may now sleep until this changes.
        let waits = |msg: &NetMsg| msg.opcode == NET_OP_POLL || matches!(status, exo_syscall_abi::EAGAIN | exo_syscall_abi::EINPROGRESS);
        if let Some((place, snapshot)) = msg.filter(waits).and_then(|msg| self.sockets.find(msg.fd)) {
            self.watched.add(place, snapshot.handle, self.iface.poll_socket(&snapshot));
        }
        match msg.map(|msg| msg.opcode) {
            Some(NET_OP_HANDSHAKE | NET_OP_POLL | NET_OP_GETSOCKNAME | NET_OP_GETPEERNAME | NET_OP_GETSOCKOPT) | None => {
                self.tick_if_late();
            }
            Some(_) => self.tick(),
        }
    }
}
