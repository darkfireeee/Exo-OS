use crate::loopback_dev::LoopbackIpDevice;
use super::phy_dev::ExoSmoltcpDevice;
use super::iface_ops::skip_strangers;
use super::domains::socket_set_for;
use super::storage::{endpoint_of, ip_addr, ip_listen_addr, ip_of, random_u64, UDP_BUFFER_SIZE};
use super::{SmoltcpIface, TcpConnectStatus};
use crate::buf_pool::NetBufPool;
use crate::socket_table::{SocketKind, SocketSnapshot, SocketState};
use crate::virtio_device::ExoNetDevice;
use exo_syscall_abi as syscall;
use exo_syscall_abi::Ip;
use smoltcp::iface::{Config, Interface, SocketHandle, SocketSet};
use smoltcp::socket::{icmp, tcp, udp};
use smoltcp::time::Instant;
use smoltcp::wire::{EthernetAddress, HardwareAddress, IpAddress, IpCidr, IpEndpoint, IpListenEndpoint, Ipv6Address};

/// The largest datagram in one IPv6 packet: nobody cuts them, neither smoltcp nor the routers.
const MAX_UDP_V6: usize = 1500 - 48;

/// Programs may only ask for an echo, or answer one: the other messages of ICMP tell machines where to send
/// their packets.
fn is_echo(to: Ip, data: &[u8]) -> bool {
    let kinds = if to.is_v4() { [8, 0] } else { [128, 129] };
    data.len() >= 8 && kinds.contains(&data[0]) && data[1] == 0
}

/// Copies what fits, and returns how much.
fn copy_start(from: &[u8], to: &mut [u8]) -> usize {
    let size = from.len().min(to.len());
    to[..size].copy_from_slice(&from[..size]);
    size
}

impl SmoltcpIface {
    pub fn send_socket_data(
        &mut self,
        snapshot: &SocketSnapshot,
        data: &[u8],
    ) -> Result<usize, i64> {
        if data.is_empty() {
            return Ok(0);
        }
        let Some(slot) = self.socket_slot_by_exo_handle(snapshot.handle) else {
            return Err(syscall::EBADF);
        };
        if snapshot.remote_addr.is_any()
            || (snapshot.remote_port == 0 && snapshot.kind != SocketKind::Raw)
        {
            return Err(syscall::ENOTCONN);
        }
        if snapshot.kind == SocketKind::Raw && !is_echo(snapshot.remote_addr, data) {
            return Err(syscall::EPERM);
        }
        if snapshot.kind != SocketKind::Tcp {
            if snapshot.remote_addr.is_loopback() {
                self.open_datagrams(slot, snapshot, data)?;
                return self.send_inside(snapshot, data);
            }
            // What has the address of the inside cannot go out.
            if snapshot.local_addr.is_loopback() {
                return Err(syscall::EINVAL);
            }
            self.open_datagrams(slot, snapshot, data)?;
        }
        let Some(handle) = self.socket_handles[slot] else {
            return Err(syscall::EBADF);
        };

        let from = self.speaks_from(snapshot);
        let mut sockets = socket_set_for(self.socket_domains[slot]);
        match snapshot.kind {
            SocketKind::Udp => {
                if data.len() > if snapshot.remote_addr.is_v4() { UDP_BUFFER_SIZE } else { MAX_UDP_V6 } {
                    return Err(syscall::EMSGSIZE);
                }
                let socket = sockets.get_mut::<udp::Socket>(handle);
                if !socket.can_send() {
                    return Err(syscall::EAGAIN);
                }
                socket
                    .send_slice(
                        data,
                        udp::UdpMetadata {
                            local_address: from,
                            ..IpEndpoint::new(ip_addr(snapshot.remote_addr), snapshot.remote_port).into()
                        },
                    )
                    .map_err(|_| syscall::EAGAIN)?;
                Ok(data.len())
            }
            SocketKind::Tcp => {
                let socket = sockets.get_mut::<tcp::Socket>(handle);
                if !socket.may_send() {
                    return Err(syscall::EPIPE);
                }
                // The bytes of a link do not come this way: the kernel looks at it again.
                if !socket.can_send() || self.is_linked(slot) {
                    return Err(syscall::EAGAIN);
                }
                match socket.send_slice(data) {
                    Ok(0) => Err(syscall::EAGAIN),
                    Ok(n) => Ok(n),
                    Err(_) => Err(syscall::EPIPE),
                }
            }
            SocketKind::Raw => {
                let socket = sockets.get_mut::<icmp::Socket>(handle);
                socket
                    .send_slice(data, ip_addr(snapshot.remote_addr))
                    .map_err(|_| syscall::EAGAIN)?;
                Ok(data.len())
            }
        }
    }

    /// The address of this machine for a packet of this socket. `None`: any will do.
    fn speaks_from(&self, snapshot: &SocketSnapshot) -> Option<IpAddress> {
        let to = snapshot.remote_addr;
        ip_listen_addr(snapshot.local_addr).or_else(|| ip_listen_addr(self.source_for(to)).filter(|_| !to.is_v4()))
    }

    /// A socket hears once it has a port, or for ICMP the number of its first question.
    fn open_datagrams(&self, slot: usize, snapshot: &SocketSnapshot, data: &[u8]) -> Result<(), i64> {
        let handle = self.socket_handles[slot].ok_or(syscall::EBADF)?;
        let mut sockets = socket_set_for(self.socket_domains[slot]);
        if snapshot.kind == SocketKind::Udp {
            let socket = sockets.get_mut::<udp::Socket>(handle);
            if !socket.is_open() && snapshot.local_port != 0 {
                let place = IpListenEndpoint { addr: ip_listen_addr(snapshot.local_addr), port: snapshot.local_port };
                socket.bind(place).map_err(|_| syscall::EINVAL)?;
            }
        } else {
            let socket = sockets.get_mut::<icmp::Socket>(handle);
            if !socket.is_open() {
                let number = u16::from_be_bytes([data[4], data[5]]);
                socket.bind(icmp::Endpoint::Ident(number)).map_err(|_| syscall::EINVAL)?;
            }
        }
        Ok(())
    }

    pub fn recv_socket_data(
        &mut self,
        snapshot: &SocketSnapshot,
        out: &mut [u8],
        peek: bool,
    ) -> Result<(usize, Ip, u16), i64> {
        if out.is_empty() || snapshot.shutdown_rd {
            return Ok((0, snapshot.remote_addr, snapshot.remote_port));
        }
        let Some(slot) = self.socket_slot_by_exo_handle(snapshot.handle) else {
            return Err(syscall::EBADF);
        };
        let Some(handle) = self.socket_handles[slot] else {
            return Err(syscall::EBADF);
        };

        let mut sockets = socket_set_for(self.socket_domains[slot]);
        match snapshot.kind {
            SocketKind::Udp => {
                let socket = sockets.get_mut::<udp::Socket>(handle);
                skip_strangers(socket, snapshot);
                // `recv_slice` would lose the whole packet if a part of it does not fit.
                let (payload, from) = if peek {
                    socket.peek().map(|(payload, meta)| (payload, meta.endpoint)).map_err(|_| syscall::EAGAIN)?
                } else {
                    socket.recv().map(|(payload, meta)| (payload, meta.endpoint)).map_err(|_| syscall::EAGAIN)?
                };
                let (addr, port) = endpoint_of(from);
                Ok((copy_start(payload, out), addr, port))
            }
            SocketKind::Tcp => {
                let socket = sockets.get_mut::<tcp::Socket>(handle);
                if !socket.can_recv() && socket.may_recv() || socket.can_recv() && self.is_linked(slot) {
                    return Err(syscall::EAGAIN);
                }
                let res = if peek {
                    socket.peek_slice(out)
                } else {
                    socket.recv_slice(out)
                };
                match res {
                    Ok(n) => Ok((n, snapshot.remote_addr, snapshot.remote_port)),
                    Err(tcp::RecvError::Finished) => {
                        Ok((0, snapshot.remote_addr, snapshot.remote_port))
                    }
                    // The peer has not said that it was done: what has been received may be cut,
                    // and only the program can say what that means.
                    Err(tcp::RecvError::InvalidState) => match snapshot.state {
                        SocketState::Connected | SocketState::Shutdown => Err(syscall::ECONNRESET),
                        _ => Err(syscall::ENOTCONN),
                    },
                }
            }
            SocketKind::Raw => {
                let socket = sockets.get_mut::<icmp::Socket>(handle);
                loop {
                    let (payload, addr) = socket.recv().map_err(|_| syscall::EAGAIN)?;
                    if snapshot.hears(ip_of(addr), 0) {
                        return Ok((copy_start(payload, out), ip_of(addr), 0));
                    }
                }
            }
        }
    }

    pub const fn ip(&self) -> u32 {
        self.ip
    }

    pub const fn mac(&self) -> [u8; 6] {
        self.mac
    }

    pub fn set_mac(&mut self, mac: [u8; 6]) {
        if mac == [0; 6] || mac == self.mac {
            return;
        }
        self.mac = mac;
        if let Some(iface) = self.iface.as_mut() {
            iface.set_hardware_addr(EthernetAddress(mac).into());
        }
        self.restart_ipv6();
    }

    pub const fn prefix_len(&self) -> u8 {
        self.prefix_len
    }

    pub fn tcp_connect_status(&self, snapshot: &SocketSnapshot) -> TcpConnectStatus {
        let Some(slot) = self.socket_slot_by_exo_handle(snapshot.handle) else {
            return TcpConnectStatus::Failed;
        };
        let Some(handle) = self.socket_handles[slot] else {
            return TcpConnectStatus::Failed;
        };
        let sockets = socket_set_for(self.socket_domains[slot]);
        let socket = sockets.get::<tcp::Socket>(handle);
        match socket.state() {
            tcp::State::Established | tcp::State::CloseWait => TcpConnectStatus::Established,
            tcp::State::Closed | tcp::State::TimeWait => TcpConnectStatus::Failed,
            _ => TcpConnectStatus::Pending,
        }
    }

    pub(super) fn ensure_lo_iface(&mut self, now: Instant) {
        if self.lo_iface.is_some() {
            return;
        }
        let mut lo_dev = LoopbackIpDevice::default();
        let mut config = Config::new(HardwareAddress::Ip);
        config.random_seed = [random_u64(), random_u64()];
        let mut iface = Interface::new(config, &mut lo_dev, now);
        iface.update_ip_addrs(|addrs| {
            addrs.clear();
            let _ = addrs.push(IpCidr::new(IpAddress::v4(127, 0, 0, 1), 8));
            let _ = addrs.push(IpCidr::new(IpAddress::Ipv6(Ipv6Address::LOCALHOST), 128));
        });
        self.lo_iface = Some(iface);
    }

    pub(super) fn ensure_iface(&mut self, device: &mut ExoNetDevice, pool: &NetBufPool, now: Instant) {
        if self.iface.is_some() {
            return;
        }

        let mut smol_device = ExoSmoltcpDevice::new(device, pool);
        let mut config = Config::new(EthernetAddress(self.mac).into());
        // The first sequence number of every TCP connection comes from there.
        config.random_seed = [random_u64(), random_u64()];
        self.iface = Some(Interface::new(config, &mut smol_device, now));
        self.restart_ipv6();
        self.apply_addresses();
    }

    pub(super) fn socket_slot_by_exo_handle(&self, exo_handle: u32) -> Option<usize> {
        self.socket_exo_handles
            .iter()
            .position(|&stored| stored == exo_handle)
    }

    pub(super) fn apply_tcp_state(
        &mut self,
        handle: SocketHandle,
        sockets: &mut SocketSet<'static>,
        snapshot: &SocketSnapshot,
    ) {
        let socket = sockets.get_mut::<tcp::Socket>(handle);
        match snapshot.state {
            SocketState::Listening if snapshot.local_port != 0 => {
                if socket.state() == tcp::State::Closed {
                    let _ = socket.listen(IpListenEndpoint {
                        addr: ip_listen_addr(snapshot.local_addr),
                        port: snapshot.local_port,
                    });
                }
            }
            // Never for a connection that was open: what follows would go to another one, and nobody would know.
            SocketState::Connecting
                if snapshot.remote_port != 0 && snapshot.local_port != 0 =>
            {
                if socket.state() == tcp::State::Closed {
                    let from = self.speaks_from(snapshot);
                    let use_loopback = snapshot.remote_addr.is_loopback();
                    let target_iface = if use_loopback {
                        self.lo_iface.as_mut()
                    } else {
                        self.iface.as_mut()
                    };
                    if let Some(iface) = target_iface {
                        let local_ep = if use_loopback {
                            IpListenEndpoint {
                                addr: Some(ip_addr(if snapshot.remote_addr.is_v4() { Ip::LOOPBACK_V4 } else { Ip::LOOPBACK_V6 })),
                                port: snapshot.local_port,
                            }
                        } else {
                            IpListenEndpoint { addr: from, port: snapshot.local_port }
                        };
                        let _ = socket.connect(
                            iface.context(),
                            IpEndpoint::new(ip_addr(snapshot.remote_addr), snapshot.remote_port),
                            local_ep,
                        );
                    }
                }
            }
            SocketState::Shutdown => socket.close(),
            SocketState::Closed => socket.abort(),
            _ => {}
        }
    }

    pub(super) fn apply_udp_state(
        &mut self,
        handle: SocketHandle,
        sockets: &mut SocketSet<'static>,
        snapshot: &SocketSnapshot,
    ) {
        if snapshot.local_port == 0 {
            return;
        }
        let socket = sockets.get_mut::<udp::Socket>(handle);
        if !socket.is_open() {
            let _ = socket.bind(IpListenEndpoint {
                addr: ip_listen_addr(snapshot.local_addr),
                port: snapshot.local_port,
            });
        }
    }

    pub(super) fn apply_icmp_state(
        &mut self,
        _handle: SocketHandle,
        _sockets: &mut SocketSet<'static>,
        _snapshot: &SocketSnapshot,
    ) {
        // ICMP binding is performed in send_socket_data with the exact ICMP header identifier.
    }
}
