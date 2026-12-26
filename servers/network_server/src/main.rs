#![no_std]
#![no_main]
#![allow(dead_code)]

//! network_server V5 -- ExoNet IPC network server + 64 KiB window + 127.0.0.1 loopback + DHCP.

use core::cell::UnsafeCell;
use core::panic::PanicInfo;

use spin::Mutex;

pub(crate) use exo_network_server::{
    buf_pool, dhcp, links, loopback_dev, martian, mss, ndp, places, policy_gate, protocol, routing, socket_table, stats, tcp_store,
    watched,
};

mod driver_link;
mod smoltcp_iface;
mod transient_drain;
mod virtio_device;

use buf_pool::{NetBufPool, PACKET_OFFSET};
use dhcp::DhcpAction;
use driver_link::DriverLink;
use transient_drain::IsolationState;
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
use smoltcp_iface::{SmoltcpIface, TcpConnectStatus};
use socket_table::{report_no_answer, SocketKind, SocketSnapshot, SocketState, SocketTable, MAX_SOCKETS};
use stats::NetStats;
use tcp_store::TcpStateStore;
use virtio_device::ExoNetDevice;

const ECONNREFUSED: i64 = -111;
const EINPROGRESS: i64 = -115;
const MSG_PEEK: u32 = 0x02;

const DEFAULT_IPV4: u32 = 0x0a00_020f;
const DEFAULT_PREFIX_LEN: u8 = 24;
const DEFAULT_GATEWAY: u32 = 0x0a00_0202;
const DEFAULT_DNS: u32 = 0x0a00_0203;
const CONNECT_TIMEOUT_TICKS: u64 = 500; // ~10s at 20ms recv timeout
/// Packets looked at before anything else is done.
const PACKETS_AT_ONCE: usize = 64;
/// Policy refusal reports allowed per second on the debug console.
const POLICY_LOG_BURST: u32 = 8;

/// 4 KiB-aligned 64 KiB kernel-mediated data transfer window (owned by network_server).
/// Ring 0 `net_bridge` copies caller payload into/out of this window under a mutex,
/// avoiding the 128-byte inline IPC cap without exposing client address spaces to Ring 1.
#[repr(C, align(4096))]
struct AlignedDataWindow {
    buf: UnsafeCell<[u8; NET_DATA_WINDOW_SIZE]>,
}

// SAFETY: Accessed sequentially by network_server's single service loop (under NETWORK_SERVICE)
// and mediated by Ring 0 `net_bridge` while serialized by `NET_DATA_LOCK`.
unsafe impl Sync for AlignedDataWindow {}

static NET_DATA_WINDOW: AlignedDataWindow = AlignedDataWindow {
    buf: UnsafeCell::new([0u8; NET_DATA_WINDOW_SIZE]),
};

#[derive(Clone, Copy)]
struct PendingArpPacket {
    active: bool,
    snapshot: SocketSnapshot,
    data: [u8; NET_INLINE_DATA_MAX],
    len: usize,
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

struct NetworkService {
    sockets: SocketTable,
    pool: NetBufPool,
    driver: DriverLink,
    device: ExoNetDevice,
    iface: SmoltcpIface,
    watched: watched::Watched,
    /// The kernel has refused to wake the programs: it is said once.
    is_unheard: bool,
    routes: RouteTable,
    dhcp: dhcp::DhcpClient,
    dhcp_last_tx_tick: u64,
    stats: NetStats,
    tcp_store: TcpStateStore,
    isolation: IsolationState,
    bootstrapped: bool,
    ticks: u64,
    last_tick_ms: u64,
    unsupported_msg_ops: u64,
    reported_no_hardware_route: bool,
    pending_arp: PendingArpPacket,
    /// Network policy admissions installed by `net_policy_server` (phase 4).
    policy: PolicyGate,
    /// Rate limit for policy refusal reports (refilled once per second).
    policy_log_budget: u32,
    policy_log_refill_ms: u64,
    /// Last refusal logged (pid, ip, port, ms): a retried connect is logged once.
    policy_log_last: (u32, Ip, u16, u64),
    /// Given by the server of the network, not guessed.
    has_lease: bool,
    dns_v4: u32,
}

impl NetworkService {
    const fn new() -> Self {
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

    fn bootstrap(&mut self) {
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
    fn tick_if_late(&mut self) {
        const LATE_MS: u64 = 5;
        if monotonic_ms().saturating_sub(self.last_tick_ms) >= LATE_MS {
            self.tick();
        }
    }

    fn tick(&mut self) {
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
    fn flush_all(&mut self) {
        self.driver.flush(&mut self.device, &self.pool, true);
    }

    fn handle_driver_ctrl(&mut self, ctrl: DriverCtrlMsg) {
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
    fn has_room_for_packets(&self) -> bool {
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
    fn serve_links(&mut self) {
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
    fn dispatch_raw_call(&mut self, payload: &[u8]) -> (NetReply, [u8; NET_INLINE_DATA_MAX], usize) {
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
    fn after_answer(&mut self, payload: &[u8], status: i64) {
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

    fn handle_handshake(&self) -> NetReply {
        let my_pid = unsafe { exo_syscall_abi::syscall0(exo_syscall_abi::SYS_GETPID) }.max(0) as u32;
        let window_va = NET_DATA_WINDOW.buf.get() as u64;
        NetReply::ok(0)
            .with_u32(0, my_pid)
            .with_u64(8, window_va)
            .with_u32(16, NET_DATA_WINDOW_SIZE as u32)
            .with_u64(24, &raw const smoltcp_iface::LINKS as u64)
    }

    fn handle_poll(&mut self, msg: NetMsg) -> NetReply {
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

    #[inline]
    fn is_sender_inet_blocked(sender_pid: u32) -> bool {
        if sender_pid <= 1 {
            return false;
        }
        let r = exo_syscall_abi::peer_restrictions(sender_pid);
        (r & (exo_syscall_abi::EXO_RESTRICT_SANDBOX_FULL
            | exo_syscall_abi::EXO_RESTRICT_NO_NETWORK
            | exo_syscall_abi::EXO_RESTRICT_NO_INET))
            != 0
    }

    #[inline]
    fn is_sender_unix_blocked(sender_pid: u32) -> bool {
        if sender_pid <= 1 {
            return false;
        }
        let r = exo_syscall_abi::peer_restrictions(sender_pid);
        (r & (exo_syscall_abi::EXO_RESTRICT_SANDBOX_FULL | exo_syscall_abi::EXO_RESTRICT_NO_NETWORK))
            != 0
    }

    /// Network policy gate (phase 4): loopback and kernel-internal callers pass;
    /// everyone else needs an admission for their executable or service class.
    fn policy_check(&mut self, msg: &NetMsg, ip: Ip, port: u16, proto: u8, kind: u8) -> Result<(), i64> {
        if msg.sender_pid == 0 || ip.is_loopback() && kind != exo_syscall_abi::ADMIT_KIND_LISTEN {
            return Ok(());
        }
        let now = monotonic_ms();
        let mut verdict = self.policy.decide(&[msg.subject], ip, port, proto, kind, now);
        if !matches!(verdict, Verdict::Admitted(_)) {
            let class = exo_syscall_abi::peer_service_class(msg.sender_pid);
            if class != exo_syscall_abi::SVC_UNKNOWN {
                verdict = self.policy.decide(
                    &[exo_syscall_abi::subject_from_class(class)],
                    ip,
                    port,
                    proto,
                    kind,
                    now,
                );
            }
        }
        match verdict {
            Verdict::Admitted(_) => Ok(()),
            Verdict::WouldDeny => {
                self.report_policy("netpolicy: observe, would refuse", msg, ip, port, now);
                Ok(())
            }
            Verdict::Deny => {
                self.report_policy("netpolicy: refused", msg, ip, port, now);
                // What others send to a program says nothing about it.
                if kind != exo_syscall_abi::ADMIT_KIND_LISTEN {
                    report_no_answer(msg.sender_pid, ip, port);
                }
                Err(exo_syscall_abi::EACCES)
            }
        }
    }

    fn report_policy(&mut self, prefix: &str, msg: &NetMsg, ip: Ip, port: u16, now: u64) {
        let (lpid, lip, lport, lms) = self.policy_log_last;
        if lpid == msg.sender_pid && lip == ip && lport == port && now.saturating_sub(lms) < 10_000 {
            return;
        }
        self.policy_log_last = (msg.sender_pid, ip, port, now);
        if now.saturating_sub(self.policy_log_refill_ms) >= 1_000 {
            self.policy_log_budget = POLICY_LOG_BURST;
            self.policy_log_refill_ms = now;
        }
        if self.policy_log_budget == 0 {
            return;
        }
        self.policy_log_budget -= 1;
        let (pid, mode) = (msg.sender_pid, self.policy.mode());
        let end = core::net::SocketAddr::new(ip.into(), port);
        log_line(format_args!("{prefix} pid={pid} mode={mode} dst={end}\n"));
    }

    /// Control envelope from the Arbiter: only `net_policy_server` is obeyed.
    fn handle_policy_ctrl(&mut self, ctrl: DriverCtrlMsg) {
        if exo_syscall_abi::peer_service_class(ctrl.sender_pid) != exo_syscall_abi::SVC_NET_POLICY_SERVER {
            debug_write(b"netpolicy: control envelope from a non-Arbiter sender ignored\n");
            return;
        }
        let hdr_size = core::mem::size_of::<exo_syscall_abi::PolicyCtrlHeader>();
        let entry_size = core::mem::size_of::<exo_syscall_abi::AdmitEntry>();
        // SAFETY: `PolicyCtrlHeader` is plain `repr(C)` data and the payload is 192 bytes.
        let hdr = unsafe {
            core::ptr::read_unaligned(ctrl.payload.as_ptr() as *const exo_syscall_abi::PolicyCtrlHeader)
        };
        let mut entries = [exo_syscall_abi::AdmitEntry::default(); exo_syscall_abi::POLICY_CTRL_MAX_ENTRIES];
        for (i, e) in entries.iter_mut().enumerate() {
            let off = hdr_size + i * entry_size;
            // SAFETY: `off + entry_size <= 16 + 7 * 24 <= 192`; plain `repr(C)` data.
            *e = unsafe {
                core::ptr::read_unaligned(ctrl.payload[off..].as_ptr() as *const exo_syscall_abi::AdmitEntry)
            };
        }
        let mut ack = self.policy.apply(&hdr, &entries, monotonic_ms());
        ack.reaches = self.iface.reaches();
        if hdr.reply_ep != 0 {
            send_policy_ack(hdr.reply_ep, &ack);
        }
    }

    fn handle_socketpair(&mut self, msg: NetMsg) -> NetReply {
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

    fn handle_open(&mut self, msg: NetMsg) -> NetReply {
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

    fn handle_bind(&mut self, msg: NetMsg) -> NetReply {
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

    fn handle_connect(&mut self, msg: NetMsg) -> NetReply {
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

    fn handle_listen(&mut self, msg: NetMsg) -> NetReply {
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

    fn handle_accept(&mut self, msg: NetMsg) -> NetReply {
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

    fn handle_sendto_data(&mut self, msg: NetMsg, inline_data: &[u8]) -> NetReply {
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

    fn handle_recvfrom_data(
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

    fn handle_shutdown(&mut self, msg: NetMsg) -> NetReply {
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

    fn handle_getsockname(&mut self, msg: NetMsg) -> NetReply {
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

    fn handle_getpeername(&mut self, msg: NetMsg) -> NetReply {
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

    fn handle_setsockopt(&mut self, msg: NetMsg, optval: &[u8]) -> NetReply {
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

    fn handle_getsockopt(&mut self, msg: NetMsg) -> NetReply {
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

    fn handle_close(&mut self, msg: NetMsg) -> NetReply {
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

static NETWORK_SERVICE: Mutex<NetworkService> = Mutex::new(NetworkService::new());

#[no_mangle]
pub extern "C" fn _start() -> ! {
    register_endpoint();
    smoltcp_iface::read_clock();
    if let Err(errno) = smoltcp_iface::make_tcp_memory() {
        debug_errno(b"network_server: no memory for the connections, errno ", errno);
        // `init` starts it again.
        panic!("no memory");
    }
    {
        let mut service = NETWORK_SERVICE.lock();
        service.sockets.set_port_secret(smoltcp_iface::random_u64());
        service.bootstrap();
    }


    let mut raw = [0u8; RAW_MSG_SIZE];
    // The driver has said something, and what it needs is not done yet. Its next messages first: all the rest is done
    // once for all of them.
    let mut is_behind = false;
    loop {
        if !is_behind {
            NETWORK_SERVICE.lock().serve_links();
        }
        // A message does not wait behind links that never stop ringing.
        let may_sleep = !is_behind && smoltcp_iface::LINKS.bells.sleep();
        let received = recv_raw(&mut raw, may_sleep);
        smoltcp_iface::LINKS.bells.wake();
        // An error of the kernel: nothing has come.
        let n = received.unwrap_or(0);
        if n == 0 || raw[..n] == *exo_syscall_abi::LINK_BELL {
            smoltcp_iface::read_clock();
            let mut service = NETWORK_SERVICE.lock();
            let is_quiet = n == 0 && may_sleep;
            if core::mem::take(&mut is_behind) || is_quiet { service.tick() } else { service.tick_if_late() }
            if is_quiet {
                service.flush_all();
            }
            continue;
        }

        let call = parse_raw_call(&raw[..n]);
        if let Some(ctrl) = parse_driver_ctrl(&raw[..n]).filter(|_| call.is_none()) {
            let mut service = NETWORK_SERVICE.lock();
            service.handle_driver_ctrl(ctrl);
            is_behind = service.has_room_for_packets();
            if !is_behind {
                smoltcp_iface::read_clock();
                service.tick();
            }
            continue;
        }
        smoltcp_iface::read_clock();
        if core::mem::take(&mut is_behind) {
            NETWORK_SERVICE.lock().tick();
        }
        if let Some(call) = call {
            let (reply, data, data_len) = {
                let mut service = NETWORK_SERVICE.lock();
                service.dispatch_raw_call(call.payload)
            };
            let _ = if data_len == 0 {
                send_rpc_reply(call.reply_ep, call.cookie, &reply)
            } else {
                send_rpc_reply_with_data(call.reply_ep, call.cookie, &reply, &data[..data_len])
            };
            NETWORK_SERVICE.lock().after_answer(call.payload, reply.status);
        } else if let Some(ctrl) = parse_policy_ctrl(&raw[..n]) {
            NETWORK_SERVICE.lock().handle_policy_ctrl(ctrl);
        } else {
            NETWORK_SERVICE.lock().tick();
        }
    }
}

/// The time when the last message arrived.
fn monotonic_ms() -> u64 {
    smoltcp_iface::now_ms()
}

/// A line of the journal, cut if it is too long.
struct Line {
    bytes: [u8; 256],
    size: usize,
}

impl core::fmt::Write for Line {
    fn write_str(&mut self, text: &str) -> core::fmt::Result {
        let room = &mut self.bytes[self.size..];
        let size = text.len().min(room.len());
        room[..size].copy_from_slice(&text.as_bytes()[..size]);
        self.size += size;
        Ok(())
    }
}

fn log_line(text: core::fmt::Arguments) {
    let mut line = Line { bytes: [0; 256], size: 0 };
    // Never fails.
    let _ = core::fmt::write(&mut line, text);
    debug_write(&line.bytes[..line.size]);
}

/// Engine -> Arbiter ack of a policy control envelope (best effort, 10 ms).
fn send_policy_ack(reply_ep: u64, ack: &exo_syscall_abi::PolicyAck) {
    let mut out = DriverCtrlMsg::zeroed();
    out.msg_type = exo_syscall_abi::NET_CTRL_POLICY_ACK;
    // SAFETY: `PolicyAck` is plain `repr(C)` data, 16 bytes, inside the 192-byte payload.
    unsafe {
        core::ptr::write_unaligned(out.payload.as_mut_ptr() as *mut exo_syscall_abi::PolicyAck, *ack);
    }
    // SAFETY: `out` is a valid 200-byte envelope on the stack for the duration of the call.
    let rc = unsafe {
        exo_syscall_abi::syscall6(
            exo_syscall_abi::SYS_IPC_SEND,
            reply_ep,
            &out as *const DriverCtrlMsg as u64,
            core::mem::size_of::<DriverCtrlMsg>() as u64,
            exo_syscall_abi::IPC_FLAG_INJECT_SRC_PID | exo_syscall_abi::ipc_send_timeout_flags(10),
            0,
            0,
        )
    };
    if rc < 0 {
        debug_write(b"netpolicy: ack send failed\n");
    }
}

/// `/etc/resolv.conf` leads to it. The directory belongs to this server: see `places.rs` of `init`.
const RESOLV_CONF: &[u8] = b"/run/network/resolv.conf\0";

fn seed_default_resolv_conf(dns_ip: u32) {
    let path = RESOLV_CONF;
    let fd =
        unsafe { exo_syscall_abi::syscall2(exo_syscall_abi::SYS_OPEN, path.as_ptr() as u64, 0) };
    if fd >= 0 {
        let _ = unsafe { exo_syscall_abi::syscall1(exo_syscall_abi::SYS_CLOSE, fd as u64) };
        return;
    }
    write_resolv_conf([Ip::v4(dns_ip)]);
}

fn write_resolv_conf(servers: impl IntoIterator<Item = Ip>) {
    let path = RESOLV_CONF;
    // O_WRONLY (1) | O_CREAT (0x40) | O_TRUNC (0x200)
    let fd = unsafe {
        exo_syscall_abi::syscall3(
            exo_syscall_abi::SYS_OPEN,
            path.as_ptr() as u64,
            1 | 0x40 | 0x200,
            0o644,
        )
    };
    if fd < 0 {
        return;
    }
    let mut text = Line { bytes: [0; 256], size: 0 };
    for server in servers {
        // Never fails.
        let _ = core::fmt::write(&mut text, format_args!("nameserver {server}\n"));
    }
    // SAFETY: `text` lives through the call, and `fd` is ours.
    unsafe {
        exo_syscall_abi::syscall3(exo_syscall_abi::SYS_WRITE, fd as u64, text.bytes.as_ptr() as u64, text.size as u64);
        exo_syscall_abi::syscall1(exo_syscall_abi::SYS_CLOSE, fd as u64);
    }
}

fn configured_ipv4() -> (u32, u8) {
    let mut buf = [0u8; 128];
    let path = b"/etc/network.conf\0";
    let fd =
        unsafe { exo_syscall_abi::syscall2(exo_syscall_abi::SYS_OPEN, path.as_ptr() as u64, 0) };
    if fd < 0 {
        return (DEFAULT_IPV4, DEFAULT_PREFIX_LEN);
    }
    let n = unsafe {
        exo_syscall_abi::syscall3(
            exo_syscall_abi::SYS_READ,
            fd as u64,
            buf.as_mut_ptr() as u64,
            buf.len() as u64,
        )
    };
    let _ = unsafe { exo_syscall_abi::syscall1(exo_syscall_abi::SYS_CLOSE, fd as u64) };
    if n <= 0 {
        return (DEFAULT_IPV4, DEFAULT_PREFIX_LEN);
    }
    parse_network_config(&buf[..n as usize]).unwrap_or((DEFAULT_IPV4, DEFAULT_PREFIX_LEN))
}

fn parse_network_config(buf: &[u8]) -> Option<(u32, u8)> {
    let mut i = 0usize;
    while i < buf.len() {
        if buf[i].is_ascii_digit() {
            return parse_ipv4_cidr(&buf[i..]);
        }
        i += 1;
    }
    None
}

fn parse_ipv4_cidr(buf: &[u8]) -> Option<(u32, u8)> {
    let mut i = 0usize;
    let mut octets = [0u8; 4];
    let mut part = 0usize;
    while part < 4 {
        let mut value = 0u32;
        let mut digits = 0usize;
        while i < buf.len() && buf[i].is_ascii_digit() {
            value = value
                .saturating_mul(10)
                .saturating_add((buf[i] - b'0') as u32);
            if value > 255 {
                return None;
            }
            digits += 1;
            i += 1;
        }
        if digits == 0 {
            return None;
        }
        octets[part] = value as u8;
        if part != 3 {
            if i >= buf.len() || buf[i] != b'.' {
                return None;
            }
            i += 1;
        }
        part += 1;
    }

    let mut prefix = DEFAULT_PREFIX_LEN;
    if i < buf.len() && buf[i] == b'/' {
        i += 1;
        let mut value = 0u32;
        let mut digits = 0usize;
        while i < buf.len() && buf[i].is_ascii_digit() {
            value = value
                .saturating_mul(10)
                .saturating_add((buf[i] - b'0') as u32);
            digits += 1;
            i += 1;
        }
        if digits == 0 || value > 32 {
            return None;
        }
        prefix = value as u8;
    }

    Some((
        ((octets[0] as u32) << 24)
            | ((octets[1] as u32) << 16)
            | ((octets[2] as u32) << 8)
            | octets[3] as u32,
        prefix,
    ))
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

#[panic_handler]
fn panic(info: &PanicInfo) -> ! {
    let _ = unsafe {
        exo_syscall_abi::syscall1(
            exo_syscall_abi::SYS_EXO_PHOENIX_STATE_SET,
            exo_syscall_abi::ExoPhoenixStateWire::Normal.as_syscall_arg(),
        )
    };
    exo_syscall_abi::panic_exit(b"network_server: panic\n", info)
}

fn debug_write(bytes: &[u8]) {
    if bytes.is_empty() {
        return;
    }
    unsafe {
        let _ = exo_syscall_abi::syscall3(
            exo_syscall_abi::SYS_EXO_LOG,
            bytes.as_ptr() as u64,
            bytes.len() as u64,
            1,
        );
    }
}

fn debug_errno(prefix: &[u8], err: i64) {
    debug_write(prefix);
    let negative = err < 0;
    let mut value = if negative {
        err.wrapping_neg() as u64
    } else {
        err as u64
    };
    if negative {
        debug_write(b"-");
    }
    let mut digits = [0u8; 20];
    let mut pos = digits.len();
    if value == 0 {
        pos -= 1;
        digits[pos] = b'0';
    } else {
        while value != 0 {
            pos -= 1;
            digits[pos] = b'0' + (value % 10) as u8;
            value /= 10;
        }
    }
    debug_write(&digits[pos..]);
    debug_write(b"\n");
}
