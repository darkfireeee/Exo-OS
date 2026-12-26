use super::domains::{domain_for, ext_socket_set, socket_set_for, SocketDomain};
use crate::links::Side;
use crate::places::Places;
use crate::loopback_dev::{LoopbackIpDevice, LOOPBACK_QUEUE};
use super::phy_dev::{ExoSmoltcpDevice, LAST_EGRESS_SENT_IPV4, LAST_EGRESS_WAS_ARP};
use super::storage::{
    endpoint_of, make_icmp_socket, make_tcp_socket, make_udp_socket, memory_of, smoltcp_now_ms,
};
use super::{
    ListenerPool, SmoltcpIface, EPOLLERR, EPOLLHUP, EPOLLIN,
    EPOLLOUT, EPOLLRDHUP, LISTEN_BACKLOG_SLOTS, MAX_LISTENERS,
    SOCKET_STORAGE_LEN,
};
use crate::buf_pool::NetBufPool;
use crate::socket_table::{SocketKind, SocketSnapshot, SocketState};
use crate::virtio_device::ExoNetDevice;
use exo_syscall_abi as syscall;
use exo_syscall_abi::Ip;
use smoltcp::iface::{Interface, PollIngressSingleResult, PollResult};
use smoltcp::socket::{icmp, tcp, udp, Socket};
use smoltcp::wire::{IpAddress, IpEndpoint, IpListenEndpoint};

impl SmoltcpIface {
    pub const fn empty() -> Self {
        Self {
            mac: [0; 6],
            ip: 0,
            prefix_len: 0,
            gateway: 0x0a00_0202,
            ingress_ticks: 0,
            egress_ticks: 0,
            iface: None,
            lo_iface: None,
            socket_handles: [None; SOCKET_STORAGE_LEN],
            socket_domains: [SocketDomain::External; SOCKET_STORAGE_LEN],
            socket_exo_handles: [0; SOCKET_STORAGE_LEN],
            sides: [Side::new(); SOCKET_STORAGE_LEN],
            places: Places::new(),
            deadlines: [None; SOCKET_STORAGE_LEN],
            listener_pools: [ListenerPool::empty(); MAX_LISTENERS],
            dhcp_slot: None,
            has_ipv4: true,
            ipv6: None,
            ndp_slot: None,
        }
    }

    pub fn init(mac: [u8; 6], ip: u32, prefix_len: u8) -> Self {
        Self {
            mac,
            ip,
            prefix_len,
            gateway: 0x0a00_0202,
            ingress_ticks: 0,
            egress_ticks: 0,
            iface: None,
            lo_iface: None,
            socket_handles: [None; SOCKET_STORAGE_LEN],
            socket_domains: [SocketDomain::External; SOCKET_STORAGE_LEN],
            socket_exo_handles: [0; SOCKET_STORAGE_LEN],
            sides: [Side::new(); SOCKET_STORAGE_LEN],
            places: Places::new(),
            deadlines: [None; SOCKET_STORAGE_LEN],
            listener_pools: [ListenerPool::empty(); MAX_LISTENERS],
            dhcp_slot: None,
            has_ipv4: true,
            ipv6: None,
            ndp_slot: None,
        }
    }

    /// Moves an existing socket slot cleanly between the External and Loopback `SocketSet`s
    /// without resetting its buffers or options.
    pub(super) fn migrate_socket_domain(&mut self, slot: usize, target: SocketDomain) {
        if slot >= SOCKET_STORAGE_LEN || self.socket_domains[slot] == target {
            return;
        }
        let Some(old_handle) = self.socket_handles[slot] else {
            self.socket_domains[slot] = target;
            return;
        };
        let sock = {
            let mut from_set = socket_set_for(self.socket_domains[slot]);
            from_set.remove(old_handle)
        };
        let mut to_set = socket_set_for(target);
        let new_handle = match sock {
            Socket::Tcp(mut s) => {
                s.set_ack_delay(target.acknowledgement_delay());
                s.set_congestion_control(target.congestion_control());
                to_set.add(s)
            }
            Socket::Udp(s) => to_set.add(s),
            Socket::Icmp(s) => to_set.add(s),
            Socket::Raw(s) => to_set.add(s),
        };
        self.socket_handles[slot] = Some(new_handle);
        self.socket_domains[slot] = target;
    }

    /// Gives a TCP socket that has not started its new buffers.
    fn make_tcp_again(&mut self, slot: usize, snapshot: &SocketSnapshot) {
        if let Some(former) = self.socket_handles[slot].take() {
            let domain = self.socket_domains[slot];
            let mut sockets = socket_set_for(domain);
            sockets.remove(former);
            self.socket_handles[slot] = Some(sockets.add(make_tcp_socket(memory_of(self.places.of(slot)), domain)));
            drop(sockets);
            self.apply_socket_options(snapshot);
        }
    }

    pub fn register_socket(&mut self, exo_handle: u32, kind: SocketKind) -> Result<(), i64> {
        if self.socket_slot_by_exo_handle(exo_handle).is_some() {
            return Ok(());
        }
        let slot = self.take_free_slot().ok_or(syscall::ENOBUFS)?;

        let mut sockets = ext_socket_set();
        let handle = match kind {
            SocketKind::Tcp => sockets.add(make_tcp_socket(memory_of(self.places.of(slot)), SocketDomain::External)),
            SocketKind::Udp => sockets.add(make_udp_socket(slot)),
            SocketKind::Raw => sockets.add(make_icmp_socket(slot)),
        };
        self.socket_handles[slot] = Some(handle);
        self.socket_domains[slot] = SocketDomain::External;
        self.socket_exo_handles[slot] = exo_handle;
        Ok(())
    }

    pub fn unregister_socket(&mut self, exo_handle: u32) {
        // If this handle owns a listener pool, tear down all extra backlog slots too.
        for pool in &mut self.listener_pools {
            if pool.active && pool.listener_exo_handle == exo_handle {
                for s_opt in &mut pool.slots {
                    if let Some(slot) = s_opt.take() {
                        if let Some(h) = self.socket_handles[slot].take() {
                            let mut sockets = socket_set_for(self.socket_domains[slot]);
                            let _ = sockets.remove(h);
                        }
                        self.socket_domains[slot] = SocketDomain::External;
                        self.socket_exo_handles[slot] = 0;
                        self.deadlines[slot] = None;
                    }
                }
                *pool = ListenerPool::empty();
                return;
            }
        }
        let Some(slot) = self.socket_slot_by_exo_handle(exo_handle) else {
            return;
        };
        self.free_slot(slot);
    }

    pub fn ensure_interface(&mut self, device: &mut ExoNetDevice, pool: &NetBufPool) {
        let now = smoltcp_now_ms(self.egress_ticks.max(self.ingress_ticks));
        self.ensure_lo_iface(now);
        self.ensure_iface(device, pool, now);
    }

    pub fn ensure_loopback(&mut self) {
        let now = smoltcp_now_ms(self.egress_ticks.max(self.ingress_ticks));
        self.ensure_lo_iface(now);
    }

    pub fn reconfigure_ipv4(&mut self, ip: u32, prefix_len: u8, gateway: u32) {
        if ip == 0 || prefix_len == 0 || prefix_len > 32 {
            return;
        }
        self.ip = ip;
        self.prefix_len = prefix_len;
        if gateway != 0 {
            self.gateway = gateway;
        }
        self.has_ipv4 = true;
        self.apply_addresses();
    }

    /// Polls the in-process `127.0.0.1/8` loopback interface until quiescent (bounded).
    pub fn poll_loopback(&mut self) -> bool {
        let now = smoltcp_now_ms(self.egress_ticks.max(self.ingress_ticks));
        self.ensure_lo_iface(now);
        let Some(lo_iface) = self.lo_iface.as_mut() else {
            return false;
        };
        let mut lo_dev = LoopbackIpDevice::default();
        let mut activity = false;
        let has_only_v6 = !SocketDomain::LoopbackV6.is_empty();
        let domains = SocketDomain::INSIDE.into_iter().take(1 + usize::from(has_only_v6));
        for _ in 0..32 {
            let mut send = |lo_iface: &mut Interface| {
                domains.clone().fold(false, |has_changed, domain| {
                    let result = lo_iface.poll_egress(now, &mut lo_dev, &mut socket_set_for(domain));
                    has_changed | matches!(result, PollResult::SocketStateChanged)
                })
            };
            let eg = send(lo_iface);
            let mut ing_any = false;
            for _ in 0..16 {
                // SAFETY: serialized under NETWORK_SERVICE mutex.
                let Some(domain) = (unsafe { (*LOOPBACK_QUEUE.queue.get()).first() }).map(|next| domain_for(next, true)) else {
                    break;
                };
                let mut sockets = socket_set_for(domain);
                match lo_iface.poll_ingress_single(now, &mut LoopbackIpDevice::default(), &mut sockets) {
                    PollIngressSingleResult::None => break,
                    PollIngressSingleResult::PacketProcessed
                    | PollIngressSingleResult::SocketStateChanged => {
                        ing_any = true;
                        activity = true;
                        refuse_strangers(&self.listener_pools, &self.socket_handles, domain, &mut sockets);
                    }
                }
            }
            let eg2 = send(lo_iface);
            // SAFETY: serialized under NETWORK_SERVICE mutex.
            let q_empty = unsafe { (*LOOPBACK_QUEUE.queue.get()).is_empty() };
            let progressed = ing_any || eg || eg2;
            if progressed {
                activity = true;
            }
            if !progressed && q_empty {
                break;
            }
        }
        activity
    }

    pub fn apply_socket_state(&mut self, snapshot: &SocketSnapshot) {
        if snapshot.kind == SocketKind::Tcp && snapshot.state == SocketState::Listening {
            self.setup_tcp_listener_pool(snapshot);
            return;
        }
        let Some(slot) = self.socket_slot_by_exo_handle(snapshot.handle) else {
            return;
        };
        // A connection goes to the domain owning its traffic before entering smoltcp state transitions.
        // Datagrams stay in the external one: see `local.rs`.
        match snapshot.kind {
            SocketKind::Tcp
                if snapshot.state == SocketState::Connecting
                    && !snapshot.remote_addr.is_any() =>
            {
                let target = SocketDomain::of(snapshot.remote_addr, snapshot.only_v6);
                let is_closed = self.socket_handles[slot].is_some_and(|h| {
                    let s = socket_set_for(self.socket_domains[slot]);
                    s.get::<tcp::Socket>(h).state() == tcp::State::Closed
                });
                if is_closed {
                    self.migrate_socket_domain(slot, target);
                    if !target.is_inside() && self.enlarge(slot) {
                        self.make_tcp_again(slot, snapshot);
                    }
                }
            }
            SocketKind::Udp if snapshot.only_v6 => self.migrate_socket_domain(slot, SocketDomain::ExternalV6),
            _ => {}
        }
        let Some(handle) = self.socket_handles[slot] else {
            return;
        };
        let mut sockets = socket_set_for(self.socket_domains[slot]);
        match snapshot.kind {
            SocketKind::Tcp => self.apply_tcp_state(handle, &mut sockets, snapshot),
            SocketKind::Udp => self.apply_udp_state(handle, &mut sockets, snapshot),
            SocketKind::Raw => self.apply_icmp_state(handle, &mut sockets, snapshot),
        }
    }

    pub fn apply_socket_options(&mut self, snapshot: &SocketSnapshot) {
        let Some(slot) = self.socket_slot_by_exo_handle(snapshot.handle) else {
            return;
        };
        let Some(handle) = self.socket_handles[slot] else {
            return;
        };
        let mut sockets = socket_set_for(self.socket_domains[slot]);
        match snapshot.kind {
            SocketKind::Tcp => {
                let sock = sockets.get_mut::<tcp::Socket>(handle);
                sock.set_nagle_enabled(!snapshot.nodelay);
                sock.set_hop_limit(Some(snapshot.ttl.max(1)));
            }
            SocketKind::Udp => {
                let sock = sockets.get_mut::<udp::Socket>(handle);
                sock.set_hop_limit(Some(snapshot.ttl.max(1)));
            }
            SocketKind::Raw => {
                let sock = sockets.get_mut::<icmp::Socket>(handle);
                sock.set_hop_limit(Some(snapshot.ttl.max(1)));
            }
        }
    }

    fn setup_tcp_listener_pool(&mut self, snapshot: &SocketSnapshot) {
        if snapshot.local_port == 0 {
            return;
        }
        let desired = (snapshot.backlog as usize).clamp(1, LISTEN_BACKLOG_SLOTS);
        let listen_ext = !snapshot.local_addr.is_loopback();
        let listen_lo = snapshot.local_addr.is_any() || snapshot.local_addr.is_loopback();
        let [outside, inside] = [Ip::ANY, Ip::LOOPBACK_V6].map(|ip| SocketDomain::of(ip, snapshot.only_v6));

        let pool_idx = if let Some(idx) = self
            .listener_pools
            .iter()
            .position(|p| p.active && p.listener_exo_handle == snapshot.handle)
        {
            idx
        } else if let Some(idx) = self.listener_pools.iter().position(|p| !p.active) {
            self.listener_pools[idx] = ListenerPool {
                active: true,
                listener_exo_handle: snapshot.handle,
                listener: *snapshot,
                ..ListenerPool::empty()
            };
            if let Some(primary_slot) = self.socket_slot_by_exo_handle(snapshot.handle) {
                let primary_dom = if listen_ext { outside } else { inside };
                self.migrate_socket_domain(primary_slot, primary_dom);
                self.listener_pools[idx].slots[0] = Some(primary_slot);
            }
            idx
        } else {
            return;
        };

        let external = core::iter::repeat_n(outside, if listen_ext { desired } else { 0 });
        let loopback = core::iter::repeat_n(inside, if listen_lo { desired } else { 0 });
        for (place, domain) in self.listener_pools[pool_idx].domains.iter_mut().zip(external.chain(loopback)) {
            *place = Some(domain);
        }
        self.refresh_listeners();
    }

    pub fn has_acceptable_connection(&self, listener_exo_handle: u32) -> bool {
        let Some(pool) = self
            .listener_pools
            .iter()
            .find(|p| p.active && p.listener_exo_handle == listener_exo_handle)
        else {
            return false;
        };
        for slot_opt in pool.slots {
            let Some(slot) = slot_opt else {
                continue;
            };
            let Some(handle) = self.socket_handles[slot] else {
                continue;
            };
            let sockets = socket_set_for(self.socket_domains[slot]);
            let state = sockets.get::<tcp::Socket>(handle).state();
            if !matches!(
                state,
                tcp::State::Listen | tcp::State::Closed | tcp::State::SynReceived
            ) {
                return true;
            }
        }
        false
    }

    /// Detaches one ready accepted TCP connection from `listener_exo_handle` and
    /// binds it to `child_exo_handle`, immediately replenishing a fresh listening slot.
    pub fn accept_ready_connection(
        &mut self,
        listener_exo_handle: u32,
        child_exo_handle: u32,
    ) -> Result<(Ip, u16, Ip, u16), i64> {
        let Some(pool_idx) = self
            .listener_pools
            .iter()
            .position(|p| p.active && p.listener_exo_handle == listener_exo_handle)
        else {
            return Err(syscall::EINVAL);
        };

        let mut ready_k: Option<usize> = None;
        let mut endpoints = (Ip::ANY, 0, Ip::ANY, 0);
        for (k, slot_opt) in self.listener_pools[pool_idx].slots.iter().enumerate() {
            let Some(slot) = *slot_opt else {
                continue;
            };
            let Some(handle) = self.socket_handles[slot] else {
                continue;
            };
            let sockets = socket_set_for(self.socket_domains[slot]);
            let sock = sockets.get::<tcp::Socket>(handle);
            if !matches!(
                sock.state(),
                tcp::State::Listen | tcp::State::Closed | tcp::State::SynReceived
            ) {
                let listener = &self.listener_pools[pool_idx].listener;
                let (la, lp) = sock.local_endpoint().map_or((listener.local_addr, listener.local_port), endpoint_of);
                let (ra, rp) = sock.remote_endpoint().map_or((Ip::ANY, 0), endpoint_of);
                endpoints = (la, lp, ra, rp);
                ready_k = Some(k);
                break;
            }
        }

        let Some(k) = ready_k else {
            return Err(syscall::EAGAIN);
        };
        let accepted_slot = self.listener_pools[pool_idx].slots[k].take().unwrap();
        // Reassign the established smoltcp slot directly to `child_exo_handle`.
        self.socket_exo_handles[accepted_slot] = child_exo_handle;
        self.deadlines[accepted_slot] = None;
        self.refresh_listeners();

        Ok(endpoints)
    }

    /// Computes real Linux `poll`/`epoll` readiness mask + available RX bytes for `snapshot`.
    /// [`Self::poll_socket`], for a program that sleeps until it changes. One that waits for room is not woken for
    /// each packet that leaves, but once a third of its queue is empty.
    pub fn state_worth_waking(&self, snapshot: &SocketSnapshot) -> (u32, u32) {
        let (mask, available) = self.poll_socket(snapshot);
        let handle = self.socket_slot_by_exo_handle(snapshot.handle).and_then(|slot| Some((slot, self.socket_handles[slot]?)));
        let is_crowded = snapshot.kind == SocketKind::Tcp && snapshot.state == SocketState::Connected && handle.is_some_and(|(slot, handle)| {
            let sockets = socket_set_for(self.socket_domains[slot]);
            let socket = sockets.get::<tcp::Socket>(handle);
            socket.may_send() && (socket.send_capacity() - socket.send_queue()) * 3 < socket.send_capacity()
        });
        (if is_crowded { mask & !EPOLLOUT } else { mask }, available)
    }

    pub fn poll_socket(&self, snapshot: &SocketSnapshot) -> (u32, u32) {
        if snapshot.kind == SocketKind::Tcp && snapshot.state == SocketState::Listening {
            return if self.has_acceptable_connection(snapshot.handle) {
                (EPOLLIN, 1)
            } else {
                (0, 0)
            };
        }

        let Some(slot) = self.socket_slot_by_exo_handle(snapshot.handle) else {
            let mut m = EPOLLHUP;
            if snapshot.so_error != 0 {
                m |= EPOLLERR | EPOLLOUT;
            }
            return (m, 0);
        };
        let Some(handle) = self.socket_handles[slot] else {
            return (EPOLLHUP, 0);
        };

        let mut sockets = socket_set_for(self.socket_domains[slot]);
        let mut mask = 0u32;
        if snapshot.so_error != 0 {
            mask |= EPOLLERR;
        }
        match snapshot.kind {
            SocketKind::Tcp => {
                let sock = sockets.get::<tcp::Socket>(handle);
                if snapshot.state == SocketState::Connecting {
                    match sock.state() {
                        tcp::State::Established | tcp::State::CloseWait => {
                            mask |= EPOLLOUT;
                            if sock.can_recv() || !sock.may_recv() {
                                mask |= EPOLLIN;
                            }
                        }
                        tcp::State::Closed | tcp::State::TimeWait => {
                            mask |= EPOLLOUT | EPOLLERR | EPOLLHUP;
                        }
                        _ => {}
                    }
                    return (mask, sock.recv_queue() as u32);
                }
                if snapshot.state == SocketState::Closed {
                    mask |= EPOLLHUP | EPOLLIN | EPOLLOUT;
                    return (mask, 0);
                }
                let avail = sock.recv_queue() as u32;
                if sock.can_recv() || !sock.may_recv() || snapshot.shutdown_rd {
                    mask |= EPOLLIN;
                }
                if !sock.may_recv() {
                    mask |= EPOLLRDHUP;
                }
                if !snapshot.shutdown_wr && sock.can_send() {
                    mask |= EPOLLOUT;
                }
                if !sock.may_recv() && !sock.may_send() {
                    mask |= EPOLLHUP;
                }
                (mask, avail)
            }
            SocketKind::Udp => {
                let sock = sockets.get_mut::<udp::Socket>(handle);
                skip_strangers(sock, snapshot);
                let mut avail = 0u32;
                if sock.can_recv() || snapshot.shutdown_rd {
                    mask |= EPOLLIN;
                    if sock.can_recv() {
                        avail = 1;
                    }
                }
                if !snapshot.shutdown_wr && sock.can_send() {
                    mask |= EPOLLOUT;
                }
                (mask, avail)
            }
            SocketKind::Raw => {
                let sock = sockets.get::<icmp::Socket>(handle);
                let avail = if sock.can_recv() { 1 } else { 0 };
                if sock.can_recv() {
                    mask |= EPOLLIN;
                }
                if sock.can_send() {
                    mask |= EPOLLOUT;
                }
                (mask, avail)
            }
        }
    }

    pub fn shutdown_tcp(
        &mut self,
        snapshot: &SocketSnapshot,
        how: u32,
        device: &mut ExoNetDevice,
        pool: &NetBufPool,
    ) {
        if snapshot.kind != SocketKind::Tcp {
            return;
        }
        if how == 1 || how == 2 {
            if let Some(slot) = self.socket_slot_by_exo_handle(snapshot.handle) {
                if let Some(handle) = self.socket_handles[slot] {
                    let domain = self.socket_domains[slot];
                    {
                        let mut sockets = socket_set_for(domain);
                        let sock = sockets.get_mut::<tcp::Socket>(handle);
                        sock.close();
                    }
                    if domain.is_inside() {
                        let _ = self.poll_loopback();
                    } else {
                        let _ = self.poll_egress(device, pool);
                    }
                }
            }
        }
    }

    pub fn poll_one(&mut self, device: &mut ExoNetDevice, pool: &NetBufPool) -> bool {
        self.ingress_ticks = self.ingress_ticks.saturating_add(1);
        let now = smoltcp_now_ms(self.ingress_ticks);
        self.ensure_lo_iface(now);
        self.ensure_iface(device, pool, now);

        let Some(iface) = self.iface.as_mut() else {
            return false;
        };
        let mut smol_device = ExoSmoltcpDevice::new(device, pool);
        let domain = smol_device.next_packet().map_or(SocketDomain::External, |packet| domain_for(packet, false));
        let mut socket_set = socket_set_for(domain);
        let result = iface.poll_ingress_single(now, &mut smol_device, &mut socket_set);
        refuse_strangers(&self.listener_pools, &self.socket_handles, domain, &mut socket_set);
        matches!(
            result,
            PollIngressSingleResult::PacketProcessed | PollIngressSingleResult::SocketStateChanged
        )
    }

    pub fn poll_egress(&mut self, device: &mut ExoNetDevice, pool: &NetBufPool) -> bool {
        use core::sync::atomic::Ordering;
        LAST_EGRESS_WAS_ARP.store(false, Ordering::Relaxed);
        LAST_EGRESS_SENT_IPV4.store(false, Ordering::Relaxed);

        self.egress_ticks = self.egress_ticks.saturating_add(1);
        let now = smoltcp_now_ms(self.egress_ticks);
        self.ensure_lo_iface(now);
        self.ensure_iface(device, pool, now);

        if let Some(iface) = self.iface.as_mut() {
            // Loop bounded up to 64 segments per pass so multi-MSS TCP bursts drain cleanly
            // (smoltcp `socket_egress` dispatches at most one segment per socket per call).
            // The first set also has what the interface sends without any socket.
            for domain in SocketDomain::OUTSIDE.into_iter().filter(|&domain| domain == SocketDomain::External || !domain.is_empty()) {
                for _ in 0..64 {
                    if device.tx_depth() >= 96 {
                        break;
                    }
                    let mut smol_device = ExoSmoltcpDevice::new(device, pool);
                    let res = iface.poll_egress(now, &mut smol_device, &mut socket_set_for(domain));
                    if !matches!(res, PollResult::SocketStateChanged) {
                        break;
                    }
                }
            }
        }

        LAST_EGRESS_WAS_ARP.load(Ordering::Relaxed) && !LAST_EGRESS_SENT_IPV4.load(Ordering::Relaxed)
    }

    // ── Internal DHCP UDP socket helpers ─────────────────────────────────────

    pub fn ensure_dhcp_socket(&mut self) -> bool {
        if self.dhcp_slot.is_some() {
            return true;
        }
        let Some(slot) = self.take_free_slot() else {
            return false;
        };
        let mut sockets = ext_socket_set();
        let mut sock = make_udp_socket(slot);
        let _ = sock.bind(IpListenEndpoint {
            addr: None,
            port: crate::dhcp::DHCP_CLIENT_PORT,
        });
        let h = sockets.add(sock);
        self.socket_handles[slot] = Some(h);
        self.socket_domains[slot] = SocketDomain::External;
        self.socket_exo_handles[slot] = 0xFFFF_FFFE; // reserved internal DHCP marker
        self.dhcp_slot = Some(slot);
        true
    }

    pub fn dhcp_send(&mut self, packet: &[u8]) -> bool {
        if !self.ensure_dhcp_socket() {
            return false;
        }
        let Some(slot) = self.dhcp_slot else {
            return false;
        };
        let Some(handle) = self.socket_handles[slot] else {
            return false;
        };
        let mut sockets = ext_socket_set();
        let sock = sockets.get_mut::<udp::Socket>(handle);
        if !sock.can_send() {
            return false;
        }
        sock.send_slice(
            packet,
            IpEndpoint::new(IpAddress::v4(255, 255, 255, 255), crate::dhcp::DHCP_SERVER_PORT),
        )
        .is_ok()
    }

    pub fn dhcp_recv(&mut self, out: &mut [u8]) -> Option<usize> {
        let slot = self.dhcp_slot?;
        let handle = self.socket_handles[slot]?;
        let mut sockets = ext_socket_set();
        let sock = sockets.get_mut::<udp::Socket>(handle);
        match sock.recv_slice(out) {
            Ok((n, _)) => Some(n),
            Err(_) => None,
        }
    }

    pub fn drain_bounded(
        &mut self,
        device: &mut ExoNetDevice,
        pool: &NetBufPool,
        max_ingress_polls: usize,
    ) -> bool {
        let mut polls = 0usize;
        while self.poll_one(device, pool) {
            polls = polls.saturating_add(1);
            if polls >= max_ingress_polls {
                return false;
            }
        }
        self.poll_egress(device, pool);
        true
    }

    pub fn drain_all(&mut self, device: &mut ExoNetDevice, pool: &NetBufPool) {
        let _ = self.drain_bounded(device, pool, usize::MAX);
    }

}

/// A listener may only speak one of IPv4 and IPv6, which smoltcp does not know. Whoever asks in the other
/// one is told that nobody is there, before the answer to its question leaves.
fn refuse_strangers(
    pools: &[ListenerPool],
    handles: &[Option<smoltcp::iface::SocketHandle>],
    domain: SocketDomain,
    sockets: &mut smoltcp::iface::SocketSet<'static>,
) {
    for pool in pools.iter().filter(|pool| pool.active) {
        for (slot, _) in pool.slots.iter().zip(pool.domains).filter(|(_, of)| *of == Some(domain)) {
            let Some(handle) = slot.and_then(|slot| handles[slot]) else { continue };
            let socket = sockets.get_mut::<tcp::Socket>(handle);
            if socket.remote_endpoint().map(endpoint_of).is_some_and(|(from, port)| !pool.listener.hears(from, port)) {
                socket.abort();
            }
        }
    }
}

/// Forgets the first packets that are not for this socket.
pub(super) fn skip_strangers(socket: &mut udp::Socket<'static>, snapshot: &SocketSnapshot) {
    while let Ok((_, meta)) = socket.peek() {
        let (from, port) = endpoint_of(meta.endpoint);
        if snapshot.hears(from, port) || socket.recv().is_err() {
            return;
        }
    }
}
