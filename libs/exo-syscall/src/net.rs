//! Network and multiplexing primitives (`socket`, `connect`, `bind`, `listen`, `accept`, `epoll`).

use crate::{abi, decode_ret, EpollEvent, SysResult};
use core::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

pub const AF_UNIX: i32 = 1;
pub const AF_INET: i32 = 2;
pub const AF_INET6: i32 = 10;

pub const SOCK_STREAM: i32 = 1;
pub const SOCK_DGRAM: i32 = 2;
pub const SOCK_NONBLOCK: i32 = 0o4000;
pub const SOCK_CLOEXEC: i32 = 0o2000000;

/// `sockaddr_in` or `sockaddr_in6`, with its size.
#[repr(C)]
struct RawSockAddr {
    bytes: [u8; 28],
    size: u32,
}

impl RawSockAddr {
    fn room() -> Self {
        Self { bytes: [0; 28], size: 28 }
    }

    fn new(addr: &SocketAddr) -> Self {
        let mut raw = Self::room();
        raw.bytes[..2].copy_from_slice(&(domain_of(addr.ip()) as u16).to_ne_bytes());
        raw.bytes[2..4].copy_from_slice(&addr.port().to_be_bytes());
        match addr.ip() {
            IpAddr::V4(ip) => {
                raw.bytes[4..8].copy_from_slice(&ip.octets());
                raw.size = 16;
            }
            IpAddr::V6(ip) => raw.bytes[8..24].copy_from_slice(&ip.octets()),
        }
        raw
    }

    /// `::ffff:a.b.c.d` is given as the IPv4 address that it is.
    fn get(&self) -> SocketAddr {
        let mut ip = [0; 16];
        ip.copy_from_slice(&self.bytes[8..24]);
        let ip = if self.bytes[..2] == (AF_INET6 as u16).to_ne_bytes() {
            Ipv6Addr::from(ip).to_canonical()
        } else {
            Ipv4Addr::new(self.bytes[4], self.bytes[5], self.bytes[6], self.bytes[7]).into()
        };
        SocketAddr::new(ip, u16::from_be_bytes([self.bytes[2], self.bytes[3]]))
    }
}

/// The kind of socket that reaches an address.
pub const fn domain_of(ip: IpAddr) -> i32 {
    match ip {
        IpAddr::V4(_) => AF_INET,
        IpAddr::V6(_) => AF_INET6,
    }
}

#[inline]
pub fn connect(fd: i32, addr: &SocketAddr) -> SysResult<()> {
    let raw = RawSockAddr::new(addr);
    // SAFETY: `raw` lives through the call, and holds as many bytes as it says.
    let ret = unsafe { abi::syscall3(abi::SYS_CONNECT, fd as u64, raw.bytes.as_ptr() as u64, raw.size.into()) };
    decode_ret(ret).map(|_| ())
}

#[inline]
pub fn bind(fd: i32, addr: &SocketAddr) -> SysResult<()> {
    let raw = RawSockAddr::new(addr);
    // SAFETY: as above.
    let ret = unsafe { abi::syscall3(abi::SYS_BIND, fd as u64, raw.bytes.as_ptr() as u64, raw.size.into()) };
    decode_ret(ret).map(|_| ())
}

/// The next connection, and where it comes from.
#[inline]
pub fn accept(fd: i32) -> SysResult<(i32, SocketAddr)> {
    let mut raw = RawSockAddr::room();
    // SAFETY: the kernel writes at most `raw.size` bytes, that `raw.bytes` has.
    let ret = unsafe { abi::syscall3(abi::SYS_ACCEPT, fd as u64, raw.bytes.as_mut_ptr() as u64, &raw mut raw.size as u64) };
    decode_ret(ret).map(|connection| (connection as i32, raw.get()))
}

#[inline]
pub fn socket(domain: i32, ty: i32, protocol: i32) -> SysResult<i32> {
    let ret = unsafe {
        abi::syscall3(
            abi::SYS_SOCKET,
            domain as u64,
            ty as u64,
            protocol as u64,
        )
    };
    decode_ret(ret).map(|fd| fd as i32)
}

#[inline]
pub fn listen(fd: i32, backlog: i32) -> SysResult<()> {
    let ret = unsafe { abi::syscall2(abi::SYS_LISTEN, fd as u64, backlog as u64) };
    decode_ret(ret).map(|_| ())
}

/// `to`: for a socket that is not connected.
#[inline]
pub fn sendto(fd: i32, buf: &[u8], flags: u32, to: Option<&SocketAddr>) -> SysResult<usize> {
    let raw = to.map(RawSockAddr::new);
    let (at, size) = raw.as_ref().map_or((0, 0), |raw| (raw.bytes.as_ptr() as u64, raw.size));
    // SAFETY: `buf` and `raw` live through the call, with the sizes that are given.
    let ret = unsafe {
        abi::syscall6(abi::SYS_SENDTO, fd as u64, buf.as_ptr() as u64, buf.len() as u64, flags.into(), at, size.into())
    };
    decode_ret(ret)
}

#[inline]
pub fn recvfrom(fd: i32, buf: &mut [u8], flags: u32, from: Option<&mut SocketAddr>) -> SysResult<usize> {
    let mut raw = RawSockAddr::room();
    let (at, size_at) = match from {
        Some(_) => (raw.bytes.as_mut_ptr() as u64, &raw mut raw.size as u64),
        None => (0, 0),
    };
    // SAFETY: the kernel writes at most `buf.len()` bytes in `buf`, and `raw.size` ones in `raw.bytes`.
    let ret = unsafe {
        abi::syscall6(abi::SYS_RECVFROM, fd as u64, buf.as_mut_ptr() as u64, buf.len() as u64, flags.into(), at, size_at)
    };
    let size = decode_ret(ret)?;
    if let Some(from) = from {
        *from = raw.get();
    }
    Ok(size)
}

pub const SOL_SOCKET: i32 = 1;
pub const SO_RCVTIMEO: i32 = 20;
pub const SO_SNDTIMEO: i32 = 21;

/// `struct timeval` as `SO_RCVTIMEO` / `SO_SNDTIMEO` expect it.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct Timeval {
    pub tv_sec: i64,
    pub tv_usec: i64,
}

/// Sets `SO_RCVTIMEO` or `SO_SNDTIMEO` (`optname`) on `fd`.
#[inline]
pub fn set_socket_timeout(fd: i32, optname: i32, timeout: Timeval) -> SysResult<()> {
    // SAFETY: `timeout` lives on the stack for the whole call and the length
    // passed is exactly `size_of::<Timeval>()`; the kernel only reads it.
    let ret = unsafe {
        abi::syscall5(
            abi::SYS_SETSOCKOPT,
            fd as u64,
            SOL_SOCKET as u64,
            optname as u64,
            &timeout as *const Timeval as u64,
            core::mem::size_of::<Timeval>() as u64,
        )
    };
    decode_ret(ret).map(|_| ())
}

#[inline]
pub fn shutdown(fd: i32, how: i32) -> SysResult<()> {
    let ret = unsafe { abi::syscall2(abi::SYS_SHUTDOWN, fd as u64, how as u64) };
    decode_ret(ret).map(|_| ())
}

#[inline]
pub fn epoll_create1(flags: u32) -> SysResult<i32> {
    let ret = unsafe { abi::syscall1(abi::SYS_EPOLL_CREATE1, flags as u64) };
    decode_ret(ret).map(|fd| fd as i32)
}

#[inline]
pub fn epoll_ctl(epfd: i32, op: i32, fd: i32, event: Option<&EpollEvent>) -> SysResult<()> {
    let ev_ptr = event.map(|e| e as *const EpollEvent as u64).unwrap_or(0);
    let ret = unsafe {
        abi::syscall4(
            abi::SYS_EPOLL_CTL,
            epfd as u64,
            op as u64,
            fd as u64,
            ev_ptr,
        )
    };
    decode_ret(ret).map(|_| ())
}

#[inline]
pub fn epoll_wait(epfd: i32, events: &mut [EpollEvent], timeout_ms: i32) -> SysResult<usize> {
    let ret = unsafe {
        abi::syscall4(
            abi::SYS_EPOLL_WAIT,
            epfd as u64,
            events.as_mut_ptr() as u64,
            events.len() as u64,
            timeout_ms as i64 as u64,
        )
    };
    decode_ret(ret)
}

/// `net_resolve`: resolve `name` through the network policy Arbiter (network/TLS plan, phase 4). Writes its
/// addresses into `out` and returns how many. They are admitted for the caller's next `connect`; `EACCES`
/// means no Pact covers the name for this program.
#[inline]
pub fn resolve(name: &[u8], port: u16, out: &mut [IpAddr]) -> SysResult<usize> {
    let mut found = [[0u8; 16]; 8];
    // SAFETY: `name` and `found` live through the call, with the sizes that are given.
    let ret = unsafe {
        abi::syscall6(
            abi::SYS_NET_RESOLVE,
            name.as_ptr() as u64,
            name.len() as u64,
            port as u64,
            found.as_mut_ptr() as u64,
            found.len().min(out.len()) as u64,
            abi::NET_RESOLVE_ALL,
        )
    };
    let count: usize = decode_ret(ret).map(|count| count as usize)?;
    for (place, ip) in out.iter_mut().zip(found).take(count) {
        *place = Ipv6Addr::from(ip).to_canonical();
    }
    Ok(count)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_there_and_back() {
        for text in ["10.0.2.2:80", "[2001:db8::7]:443", "0.0.0.0:0", "[::1]:65535"] {
            let address: SocketAddr = text.parse().unwrap();
            assert_eq!(RawSockAddr::new(&address).get(), address);
        }
        let mapped: SocketAddr = "[::ffff:192.0.2.1]:5".parse().unwrap();
        assert_eq!(RawSockAddr::new(&mapped).get(), "192.0.2.1:5".parse().unwrap());
        assert_eq!((RawSockAddr::new(&mapped).size, RawSockAddr::new(&"1.2.3.4:5".parse().unwrap()).size), (28, 16));
    }
}
