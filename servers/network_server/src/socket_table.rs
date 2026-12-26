use exo_syscall_abi as syscall;
use exo_syscall_abi::Ip;

pub const MAX_SOCKETS: usize = 64;
const HANDLE_TAG: u32 = 0x4000_0000;
const HANDLE_TAG_MASK: u32 = 0xf000_0000;
const HANDLE_GENERATION_MASK: u32 = 0x0fff;
const HANDLE_INDEX_MASK: u32 = 0xffff;
const AF_INET: u32 = 2;
const AF_INET6: u32 = 10;
const IPPROTO_ICMPV6: u32 = 58;
const SOCK_STREAM: u32 = 1;
const SOCK_DGRAM: u32 = 2;
const SOCK_RAW: u32 = 3;
const SOCK_TYPE_MASK: u32 = 0x0f;

/// FIX-11: Strict kernel-attested authorization for `SOCK_RAW`.
/// Removes both the hardcoded static PID list and the insecure `|| sender_pid >= 18` bypass.
/// - `InitServer` / `NetworkServer` may open `SOCK_RAW` (protocol 0 or ICMP=1).
/// - `ExoCompositor` / `Exosh` may open ICMP-only (`protocol == 1`) for built-in ping diagnostics.
/// - Any unprivileged Ring 3 process (`SVC_UNKNOWN`) is strictly denied with `EPERM`.
#[inline]
pub const fn service_allows_raw_socket(sender_pid: u32, service_class: u8, protocol: u32) -> bool {
    if sender_pid == 1
        || service_class == syscall::SVC_INIT_SERVER
        || service_class == syscall::SVC_NETWORK_SERVER
    {
        return matches!(protocol, 0 | 1 | IPPROTO_ICMPV6);
    }
    if matches!(protocol, 1 | IPPROTO_ICMPV6)
        && (service_class == syscall::SVC_EXO_COMPOSITOR || service_class == syscall::SVC_EXOSH)
    {
        return true;
    }
    false
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SocketKind {
    Tcp,
    Udp,
    Raw,
}

impl SocketKind {
    pub fn from_domain_type_for_service(
        domain: u32,
        ty: u32,
        protocol: u32,
        sender_pid: u32,
        service_class: u8,
    ) -> Result<Self, i64> {
        let icmp = match domain {
            AF_INET => 1,
            AF_INET6 => IPPROTO_ICMPV6,
            _ => return Err(syscall::EAFNOSUPPORT),
        };
        match ty & SOCK_TYPE_MASK {
            SOCK_STREAM => Ok(Self::Tcp),
            SOCK_DGRAM => Ok(Self::Udp),
            SOCK_RAW if protocol == 0 || protocol == icmp => {
                if service_allows_raw_socket(sender_pid, service_class, protocol) {
                    Ok(Self::Raw)
                } else {
                    Err(syscall::EPERM)
                }
            }
            SOCK_RAW => Err(syscall::EOPNOTSUPP),
            _ => Err(syscall::EINVAL),
        }
    }

    pub fn from_domain_type_privileged(
        domain: u32,
        ty: u32,
        protocol: u32,
        sender_pid: u32,
    ) -> Result<Self, i64> {
        let class = if sender_pid == 1 {
            syscall::SVC_INIT_SERVER
        } else {
            syscall::SVC_UNKNOWN
        };
        Self::from_domain_type_for_service(domain, ty, protocol, sender_pid, class)
    }

    /// For the domains that this function has accepted.
    pub const fn is_v6(domain: u32) -> bool {
        domain == AF_INET6
    }

    pub fn from_domain_type(domain: u32, ty: u32, protocol: u32) -> Result<Self, i64> {
        Self::from_domain_type_privileged(domain, ty, protocol, 1)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum SocketState {
    Closed,
    Open,
    Bound,
    Listening,
    Connecting,
    Connected,
    Shutdown,
}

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

/// Tells `exo_shield` that a program did not get what it wanted at an address: one that tries them all is confined.
pub fn report_no_answer(pid: u32, addr: Ip, port: u16) {
    let bytes = addr.0;
    let half = |at: usize| u64::from_le_bytes(core::array::from_fn(|i| bytes[at + i]));
    let place = half(0).rotate_left(29) ^ half(8).rotate_left(7) ^ u64::from(port).wrapping_mul(0xFF51_AFD7_ED55_8CCD);
    syscall::report_to_shield(pid, place);
}

impl SocketSnapshot {
    fn report_no_answer(&self) {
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

/// Whether a socket of this kind has anything to do with an address.
const fn speaks(is_v6: bool, only_v6: bool, ip: Ip) -> bool {
    if ip.is_v4() { !is_v6 || !only_v6 } else { is_v6 }
}

impl SocketSnapshot {
    /// Whether what comes from there is for this socket. Once connected, it only hears its peer.
    pub fn hears(&self, from: Ip, port: u16) -> bool {
        let is_peer = self.remote_addr == from && (self.remote_port == port || self.kind == SocketKind::Raw);
        speaks(self.is_v6, self.only_v6, from) && (self.state != SocketState::Connected || is_peer)
    }
}

#[derive(Clone, Copy)]
struct SocketRecord {
    active: bool,
    generation: u16,
    owner_pid: u32,
    kind: SocketKind,
    state: SocketState,
    is_v6: bool,
    only_v6: bool,
    local_addr: Ip,
    local_port: u16,
    remote_addr: Ip,
    remote_port: u16,
    pending_rx: u32,
    tx_bytes: u64,
    rx_bytes: u64,
    shutdown_rd: bool,
    shutdown_wr: bool,
    so_error: i32,
    backlog: u32,
    nodelay: bool,
    ttl: u8,
    reuseaddr: bool,
    broadcast: bool,
    multicast_loop: bool,
    multicast_ttl: u8,
    linger_onoff: i32,
    linger_secs: i32,
    connect_started_tick: u64,
}

impl SocketRecord {
    const fn empty() -> Self {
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
    fn overlaps(&self, other: &Self) -> bool {
        let same = self.local_addr.is_any() || other.local_addr.is_any() || self.local_addr == other.local_addr;
        let of_kind = |record: &Self, example: Ip| {
            let own = record.local_addr;
            speaks(record.is_v6, record.only_v6, example) && (own.is_any() || own.is_v4() == example.is_v4())
        };
        same && [Ip::LOOPBACK_V4, Ip::LOOPBACK_V6].into_iter().any(|example| of_kind(self, example) && of_kind(other, example))
    }
}

pub struct SocketTable {
    sockets: [SocketRecord; MAX_SOCKETS],
    /// Makes the ports of outgoing connections hard to guess.
    port_secret: u64,
    ports_given: u64,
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

    pub fn update_endpoints(
        &mut self,
        owner_pid: u32,
        handle: u32,
        local_addr: Ip,
        local_port: u16,
        remote_addr: Ip,
        remote_port: u16,
    ) -> Result<SocketSnapshot, i64> {
        let idx = self.lookup_owned(owner_pid, handle)?;
        self.sockets[idx].local_addr = local_addr;
        self.sockets[idx].local_port = local_port;
        self.sockets[idx].remote_addr = remote_addr;
        self.sockets[idx].remote_port = remote_port;
        Ok(self.snapshot(idx))
    }

    pub fn bind(
        &mut self,
        owner_pid: u32,
        handle: u32,
        local_addr: Ip,
        local_port: u16,
    ) -> Result<SocketSnapshot, i64> {
        let idx = self.lookup_owned(owner_pid, handle)?;
        self.check_kind(idx, local_addr)?;
        let port = if local_port == 0 {
            self.alloc_ephemeral_unused(self.sockets[idx].kind, |_| false)
        } else {
            local_port
        };
        if self.port_in_use(idx, &SocketRecord { local_addr, local_port: port, ..self.sockets[idx] }) {
            return Err(syscall::EADDRINUSE);
        }
        let socket = &mut self.sockets[idx];
        socket.local_addr = local_addr;
        socket.local_port = port;
        socket.state = SocketState::Bound;
        Ok(self.snapshot(idx))
    }

    pub fn listen(
        &mut self,
        owner_pid: u32,
        handle: u32,
        backlog: u32,
    ) -> Result<SocketSnapshot, i64> {
        let idx = self.lookup_owned(owner_pid, handle)?;
        if self.sockets[idx].kind != SocketKind::Tcp {
            return Err(syscall::EOPNOTSUPP);
        }
        if self.sockets[idx].local_port == 0 {
            return Err(syscall::EINVAL);
        }
        self.sockets[idx].state = SocketState::Listening;
        self.sockets[idx].backlog = backlog.clamp(1, 128);
        Ok(self.snapshot(idx))
    }

    pub fn connect(
        &mut self,
        owner_pid: u32,
        handle: u32,
        remote_addr: Ip,
        remote_port: u16,
    ) -> Result<SocketSnapshot, i64> {
        self.connect_at_tick(owner_pid, handle, remote_addr, remote_port, 0, |_| false)
    }

    /// `port_is_closing` tells the ports of connections that are closed here and not on the network yet:
    /// a new one from there to the same server would be taken for them.
    pub fn connect_at_tick(
        &mut self,
        owner_pid: u32,
        handle: u32,
        remote_addr: Ip,
        remote_port: u16,
        now_tick: u64,
        port_is_closing: impl Fn(u16) -> bool,
    ) -> Result<SocketSnapshot, i64> {
        let idx = self.lookup_owned(owner_pid, handle)?;
        let raw = self.sockets[idx].kind == SocketKind::Raw;
        self.check_kind(idx, remote_addr)?;
        if remote_addr.is_any() || (remote_port == 0 && !raw) {
            return Err(syscall::EINVAL);
        }
        if self.sockets[idx].kind == SocketKind::Tcp
            && matches!(
                self.sockets[idx].state,
                SocketState::Connecting | SocketState::Connected
            )
            && (self.sockets[idx].remote_addr != remote_addr
                || self.sockets[idx].remote_port != remote_port)
        {
            return Err(syscall::EINVAL);
        }
        if self.sockets[idx].local_port == 0 {
            self.sockets[idx].local_addr = local_for(remote_addr);
            self.sockets[idx].local_port = self.alloc_ephemeral_unused(self.sockets[idx].kind, port_is_closing);
        }
        let already_connecting = self.sockets[idx].state == SocketState::Connecting;
        self.sockets[idx].remote_addr = remote_addr;
        self.sockets[idx].remote_port = remote_port;
        if !already_connecting {
            self.sockets[idx].so_error = 0;
            self.sockets[idx].connect_started_tick = now_tick;
        }
        self.sockets[idx].state = if self.sockets[idx].kind == SocketKind::Tcp {
            if self.sockets[idx].state == SocketState::Connected {
                SocketState::Connected
            } else {
                SocketState::Connecting
            }
        } else {
            SocketState::Connected
        };
        Ok(self.snapshot(idx))
    }

    pub fn complete_tcp_connect(
        &mut self,
        owner_pid: u32,
        handle: u32,
    ) -> Result<SocketSnapshot, i64> {
        let idx = self.lookup_owned(owner_pid, handle)?;
        if self.sockets[idx].kind != SocketKind::Tcp
            || !matches!(
                self.sockets[idx].state,
                SocketState::Connecting | SocketState::Connected
            )
        {
            return Err(syscall::EINVAL);
        }
        self.sockets[idx].state = SocketState::Connected;
        self.sockets[idx].so_error = 0;
        Ok(self.snapshot(idx))
    }

    pub fn complete_tcp_connect_by_handle(&mut self, handle: u32) {
        if let Some(idx) = self.lookup_any(handle) {
            if self.sockets[idx].kind == SocketKind::Tcp
                && self.sockets[idx].state == SocketState::Connecting
            {
                self.sockets[idx].state = SocketState::Connected;
                self.sockets[idx].so_error = 0;
            }
        }
    }

    pub fn fail_tcp_connect_by_handle(&mut self, handle: u32, err: i32) {
        if let Some(idx) = self.lookup_any(handle) {
            if self.sockets[idx].kind == SocketKind::Tcp
                && self.sockets[idx].state == SocketState::Connecting
            {
                self.snapshot(idx).report_no_answer();
                self.sockets[idx].state = SocketState::Closed;
                self.sockets[idx].so_error = err;
            }
        }
    }

    pub fn connecting_sockets(&self, out: &mut [(SocketSnapshot, u64)]) -> usize {
        let mut count = 0usize;
        for idx in 0..MAX_SOCKETS {
            if count >= out.len() {
                break;
            }
            let s = self.sockets[idx];
            if s.active && s.kind == SocketKind::Tcp && s.state == SocketState::Connecting {
                out[count] = (self.snapshot(idx), s.connect_started_tick);
                count += 1;
            }
        }
        count
    }

    pub fn send_to(
        &mut self,
        owner_pid: u32,
        handle: u32,
        len: u32,
        addr: Ip,
        port: u16,
    ) -> Result<SocketSnapshot, i64> {
        let idx = self.lookup_owned(owner_pid, handle)?;
        if self.sockets[idx].shutdown_wr {
            return Err(syscall::EPIPE);
        }
        if matches!(
            self.sockets[idx].state,
            SocketState::Connecting | SocketState::Shutdown | SocketState::Closed
        ) {
            return Err(if self.sockets[idx].state == SocketState::Connecting {
                syscall::EAGAIN
            } else {
                syscall::EPIPE
            });
        }
        if !addr.is_any() && (port != 0 || self.sockets[idx].kind == SocketKind::Raw) {
            self.check_kind(idx, addr)?;
            if self.sockets[idx].kind == SocketKind::Tcp {
                const EISCONN: i64 = -106;
                return Err(EISCONN);
            }
            if self.sockets[idx].local_port == 0 {
                self.sockets[idx].local_addr = local_for(addr);
                self.sockets[idx].local_port = self.alloc_ephemeral_unused(self.sockets[idx].kind, |_| false);
            }
            let mut snap = self.snapshot(idx);
            snap.remote_addr = addr;
            snap.remote_port = port;
            self.sockets[idx].tx_bytes = self.sockets[idx].tx_bytes.saturating_add(len as u64);
            snap.tx_bytes = self.sockets[idx].tx_bytes;
            return Ok(snap);
        }
        if self.sockets[idx].state != SocketState::Connected {
            return Err(syscall::ENOTCONN);
        }
        self.sockets[idx].tx_bytes = self.sockets[idx].tx_bytes.saturating_add(len as u64);
        Ok(self.snapshot(idx))
    }

    pub fn record_recv(
        &mut self,
        owner_pid: u32,
        handle: u32,
        delivered: u32,
    ) -> Result<SocketSnapshot, i64> {
        let idx = self.lookup_owned(owner_pid, handle)?;
        self.sockets[idx].pending_rx = self.sockets[idx].pending_rx.saturating_sub(delivered);
        self.sockets[idx].rx_bytes = self.sockets[idx].rx_bytes.saturating_add(delivered as u64);
        Ok(self.snapshot(idx))
    }

    pub fn shutdown(&mut self, owner_pid: u32, handle: u32) -> Result<SocketSnapshot, i64> {
        self.shutdown_how(owner_pid, handle, 2)
    }

    pub fn shutdown_how(
        &mut self,
        owner_pid: u32,
        handle: u32,
        how: u32,
    ) -> Result<SocketSnapshot, i64> {
        if how > 2 {
            return Err(syscall::EINVAL);
        }
        let idx = self.lookup_owned(owner_pid, handle)?;
        if how == 0 || how == 2 {
            self.sockets[idx].shutdown_rd = true;
        }
        if how == 1 || how == 2 {
            self.sockets[idx].shutdown_wr = true;
        }
        if self.sockets[idx].shutdown_rd && self.sockets[idx].shutdown_wr {
            self.sockets[idx].state = SocketState::Shutdown;
        }
        Ok(self.snapshot(idx))
    }

    pub fn set_option(
        &mut self,
        owner_pid: u32,
        handle: u32,
        level: i32,
        optname: i32,
        val: &[u8],
    ) -> Result<SocketSnapshot, i64> {
        const SOL_SOCKET: i32 = 1;
        const IPPROTO_IP: i32 = 0;
        const IPPROTO_TCP: i32 = 6;
        const SO_REUSEADDR: i32 = 2;
        const SO_BROADCAST: i32 = 6;
        const SO_SNDBUF: i32 = 7;
        const SO_RCVBUF: i32 = 8;
        const SO_LINGER: i32 = 13;
        const SO_RCVTIMEO: i32 = 20;
        const SO_SNDTIMEO: i32 = 21;
        const TCP_NODELAY: i32 = 1;
        const IP_TTL: i32 = 2;
        const IP_MULTICAST_TTL: i32 = 33;
        const IP_MULTICAST_LOOP: i32 = 34;
        const IPPROTO_IPV6: i32 = 41;
        const IPV6_UNICAST_HOPS: i32 = 16;
        const IPV6_MULTICAST_HOPS: i32 = 18;
        const IPV6_MULTICAST_LOOP: i32 = 19;
        const IPV6_V6ONLY: i32 = 26;
        const ENOPROTOOPT: i64 = -92;

        let idx = self.lookup_owned(owner_pid, handle)?;
        let read_i32 = || -> Result<i32, i64> {
            if val.len() < 4 {
                return Err(syscall::EINVAL);
            }
            Ok(i32::from_ne_bytes([val[0], val[1], val[2], val[3]]))
        };

        match (level, optname) {
            (SOL_SOCKET, SO_REUSEADDR) => {
                self.sockets[idx].reuseaddr = read_i32()? != 0;
            }
            (SOL_SOCKET, SO_BROADCAST) => {
                self.sockets[idx].broadcast = read_i32()? != 0;
            }
            (SOL_SOCKET, SO_SNDBUF) | (SOL_SOCKET, SO_RCVBUF) => {
                let _ = read_i32()?;
            }
            (SOL_SOCKET, SO_LINGER) => {
                if val.len() < 8 {
                    return Err(syscall::EINVAL);
                }
                let onoff = i32::from_ne_bytes([val[0], val[1], val[2], val[3]]);
                let secs = i32::from_ne_bytes([val[4], val[5], val[6], val[7]]);
                self.sockets[idx].linger_onoff = onoff;
                self.sockets[idx].linger_secs = secs;
            }
            (SOL_SOCKET, SO_RCVTIMEO) | (SOL_SOCKET, SO_SNDTIMEO) => {
                // Timeouts are enforced by net_bridge; accept cleanly here as well.
            }
            (IPPROTO_TCP, TCP_NODELAY) => {
                if self.sockets[idx].kind != SocketKind::Tcp {
                    return Err(ENOPROTOOPT);
                }
                self.sockets[idx].nodelay = read_i32()? != 0;
            }
            (IPPROTO_IP, IP_TTL) => {
                let v = read_i32()?;
                if !(1..=255).contains(&v) {
                    return Err(syscall::EINVAL);
                }
                self.sockets[idx].ttl = v as u8;
            }
            (IPPROTO_IP, IP_MULTICAST_TTL) => {
                let v = read_i32()?;
                if !(0..=255).contains(&v) {
                    return Err(syscall::EINVAL);
                }
                self.sockets[idx].multicast_ttl = v as u8;
            }
            (IPPROTO_IP, IP_MULTICAST_LOOP) => {
                self.sockets[idx].multicast_loop = read_i32()? != 0;
            }
            (IPPROTO_IPV6, _) if !self.sockets[idx].is_v6 => return Err(ENOPROTOOPT),
            (IPPROTO_IPV6, IPV6_V6ONLY) => {
                // Too late once it has a place.
                if self.sockets[idx].local_port != 0 {
                    return Err(syscall::EINVAL);
                }
                self.sockets[idx].only_v6 = read_i32()? != 0;
            }
            (IPPROTO_IPV6, IPV6_UNICAST_HOPS | IPV6_MULTICAST_HOPS) => {
                // -1: the usual number.
                let hops = match (read_i32()?, optname) {
                    (-1, IPV6_UNICAST_HOPS) => 64,
                    (-1, _) => 1,
                    (hops, _) => u8::try_from(hops).map_err(|_| syscall::EINVAL)?,
                };
                match optname {
                    IPV6_UNICAST_HOPS => self.sockets[idx].ttl = hops,
                    _ => self.sockets[idx].multicast_ttl = hops,
                }
            }
            (IPPROTO_IPV6, IPV6_MULTICAST_LOOP) => {
                self.sockets[idx].multicast_loop = read_i32()? != 0;
            }
            _ => return Err(ENOPROTOOPT),
        }
        Ok(self.snapshot(idx))
    }

    pub fn get_option(
        &mut self,
        owner_pid: u32,
        handle: u32,
        level: i32,
        optname: i32,
    ) -> Result<(SocketSnapshot, [u8; 8], usize), i64> {
        const SOL_SOCKET: i32 = 1;
        const IPPROTO_IP: i32 = 0;
        const IPPROTO_TCP: i32 = 6;
        const SO_REUSEADDR: i32 = 2;
        const SO_TYPE: i32 = 3;
        const SO_ERROR: i32 = 4;
        const SO_BROADCAST: i32 = 6;
        const SO_SNDBUF: i32 = 7;
        const SO_RCVBUF: i32 = 8;
        const SO_LINGER: i32 = 13;
        const TCP_NODELAY: i32 = 1;
        const IP_TTL: i32 = 2;
        const IP_MULTICAST_TTL: i32 = 33;
        const IP_MULTICAST_LOOP: i32 = 34;
        const IPPROTO_IPV6: i32 = 41;
        const IPV6_UNICAST_HOPS: i32 = 16;
        const IPV6_MULTICAST_HOPS: i32 = 18;
        const IPV6_MULTICAST_LOOP: i32 = 19;
        const IPV6_V6ONLY: i32 = 26;
        const ENOPROTOOPT: i64 = -92;

        let idx = self.lookup_owned(owner_pid, handle)?;
        let mut out = [0u8; 8];
        let len = match (level, optname) {
            (SOL_SOCKET, SO_ERROR) => {
                let err = self.sockets[idx].so_error;
                self.sockets[idx].so_error = 0;
                out[0..4].copy_from_slice(&err.to_ne_bytes());
                4
            }
            (SOL_SOCKET, SO_TYPE) => {
                let ty: i32 = match self.sockets[idx].kind {
                    SocketKind::Tcp => 1,
                    SocketKind::Udp => 2,
                    SocketKind::Raw => 3,
                };
                out[0..4].copy_from_slice(&ty.to_ne_bytes());
                4
            }
            (SOL_SOCKET, SO_REUSEADDR) => {
                let v = i32::from(self.sockets[idx].reuseaddr);
                out[0..4].copy_from_slice(&v.to_ne_bytes());
                4
            }
            (SOL_SOCKET, SO_BROADCAST) => {
                let v = i32::from(self.sockets[idx].broadcast);
                out[0..4].copy_from_slice(&v.to_ne_bytes());
                4
            }
            (SOL_SOCKET, SO_SNDBUF) | (SOL_SOCKET, SO_RCVBUF) => {
                let v: i32 = 16384;
                out[0..4].copy_from_slice(&v.to_ne_bytes());
                4
            }
            (SOL_SOCKET, SO_LINGER) => {
                out[0..4].copy_from_slice(&self.sockets[idx].linger_onoff.to_ne_bytes());
                out[4..8].copy_from_slice(&self.sockets[idx].linger_secs.to_ne_bytes());
                8
            }
            (IPPROTO_TCP, TCP_NODELAY) => {
                if self.sockets[idx].kind != SocketKind::Tcp {
                    return Err(ENOPROTOOPT);
                }
                let v = i32::from(self.sockets[idx].nodelay);
                out[0..4].copy_from_slice(&v.to_ne_bytes());
                4
            }
            (IPPROTO_IP, IP_TTL) => {
                let v = self.sockets[idx].ttl as i32;
                out[0..4].copy_from_slice(&v.to_ne_bytes());
                4
            }
            (IPPROTO_IP, IP_MULTICAST_TTL) => {
                let v = self.sockets[idx].multicast_ttl as i32;
                out[0..4].copy_from_slice(&v.to_ne_bytes());
                4
            }
            (IPPROTO_IP, IP_MULTICAST_LOOP) => {
                let v = i32::from(self.sockets[idx].multicast_loop);
                out[0..4].copy_from_slice(&v.to_ne_bytes());
                4
            }
            (IPPROTO_IPV6, _) => {
                let socket = &self.sockets[idx];
                let v = match optname {
                    _ if !socket.is_v6 => return Err(ENOPROTOOPT),
                    IPV6_V6ONLY => socket.only_v6.into(),
                    IPV6_UNICAST_HOPS => socket.ttl.into(),
                    IPV6_MULTICAST_HOPS => socket.multicast_ttl.into(),
                    IPV6_MULTICAST_LOOP => socket.multicast_loop.into(),
                    _ => return Err(ENOPROTOOPT),
                };
                out[0..4].copy_from_slice(&i32::to_ne_bytes(v));
                4
            }
            _ => return Err(ENOPROTOOPT),
        };
        Ok((self.snapshot(idx), out, len))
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

    pub fn accept(&mut self, owner_pid: u32, handle: u32) -> Result<SocketSnapshot, i64> {
        let idx = self.lookup_owned(owner_pid, handle)?;
        if self.sockets[idx].state != SocketState::Listening {
            return Err(syscall::EINVAL);
        }
        Err(syscall::EAGAIN)
    }

    fn snapshot(&self, idx: usize) -> SocketSnapshot {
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

    fn lookup_any(&self, handle: u32) -> Option<usize> {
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

    fn lookup_owned(&self, owner_pid: u32, handle: u32) -> Result<usize, i64> {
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
    fn check_kind(&self, idx: usize, ip: Ip) -> Result<(), i64> {
        let socket = &self.sockets[idx];
        match speaks(socket.is_v6, socket.only_v6, ip) || (socket.is_v6 && ip == Ip::ANY) {
            true => Ok(()),
            false if socket.is_v6 => Err(syscall::ENETUNREACH),
            false => Err(syscall::EAFNOSUPPORT),
        }
    }

    /// Whether another socket than `skip_idx` keeps `wanted` from its place.
    fn port_in_use(&self, skip_idx: usize, wanted: &SocketRecord) -> bool {
        self.sockets.iter().enumerate().any(|(idx, entry)| {
            if idx == skip_idx || !entry.active || entry.kind != wanted.kind || entry.local_port != wanted.local_port {
                return false;
            }
            if matches!(entry.state, SocketState::Closed) {
                return false;
            }
            if !wanted.overlaps(entry) {
                return false;
            }
            if wanted.reuseaddr
                && (entry.state == SocketState::Shutdown
                    || (entry.reuseaddr && entry.state != SocketState::Listening))
            {
                return false;
            }
            true
        })
    }

    fn alloc_ephemeral_unused(&mut self, kind: SocketKind, taken: impl Fn(u16) -> bool) -> u16 {
        const FIRST: u16 = 49152;
        const COUNT: u64 = 16384;
        self.ports_given = self.ports_given.wrapping_add(1);
        let start = mix(self.port_secret ^ mix(self.ports_given));
        let port = |i: u64| FIRST + (start.wrapping_add(i) % COUNT) as u16;
        // There are far fewer sockets than ports: one of them is free.
        let any = SocketRecord { kind, is_v6: true, ..SocketRecord::empty() };
        let free = |port: &u16| !taken(*port) && !self.port_in_use(usize::MAX, &SocketRecord { local_port: *port, ..any });
        (0..COUNT).map(port).find(free).unwrap_or(FIRST)
    }
}

/// The local address of a socket that goes there without having chosen one.
const fn local_for(remote: Ip) -> Ip {
    match (remote.is_loopback(), remote.is_v4()) {
        (true, true) => Ip::LOOPBACK_V4,
        (true, false) => Ip::LOOPBACK_V6,
        _ => Ip::ANY,
    }
}

/// Mixes all the bits of a number (finaliser of SplitMix64).
const fn mix(value: u64) -> u64 {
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
