//! The options of a socket.

use exo_syscall_abi as syscall;
use super::kinds::SocketKind;
use super::record::SocketSnapshot;
use super::table::SocketTable;

impl SocketTable {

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
}
