//! Exo-OS TCP socket transport (`SYS_SOCKET` / `SYS_CONNECT` / `sendto` / `recvfrom`).

use core::net::{IpAddr, Ipv6Addr, SocketAddr};

use exo_syscall::net::{self, Timeval, AF_INET6, SOCK_STREAM, SO_RCVTIMEO, SO_SNDTIMEO};
use exo_syscall::SysError;

use crate::client::Transport;

/// A connected TCP socket, closed on drop.
#[derive(Debug)]
pub struct ExoTcp {
    fd: i32,
}

impl ExoTcp {
    /// Opens a TCP connection to `addr:port` with `timeout_secs` on every send
    /// and receive, so a silent peer cannot block the caller forever.
    /// Errors are positive errno values (`ETIMEDOUT` = 110 on a stalled peer).
    pub fn connect(addr: impl Into<IpAddr>, port: u16, timeout_secs: i64) -> Result<Self, i32> {
        let addr = SocketAddr::new(addr.into(), port);
        let fd = net::socket(net::domain_of(addr.ip()), SOCK_STREAM, 0).map_err(errno)?;
        let sock = Self { fd };
        let tv = Timeval {
            tv_sec: timeout_secs,
            tv_usec: 0,
        };
        net::set_socket_timeout(fd, SO_RCVTIMEO, tv).map_err(errno)?;
        net::set_socket_timeout(fd, SO_SNDTIMEO, tv).map_err(errno)?;
        net::connect(fd, &addr).map_err(errno)?;
        Ok(sock)
    }
}

/// A listening TCP socket, closed on drop.
#[derive(Debug)]
pub struct ExoTcpListener {
    fd: i32,
}

impl ExoTcpListener {
    /// Listens on `port` of every address, IPv4 and IPv6.
    pub fn bind(port: u16, backlog: i32) -> Result<Self, i32> {
        let fd = net::socket(AF_INET6, SOCK_STREAM, 0).map_err(errno)?;
        let listener = Self { fd };
        net::bind(fd, &SocketAddr::new(Ipv6Addr::UNSPECIFIED.into(), port)).map_err(errno)?;
        net::listen(fd, backlog).map_err(errno)?;
        Ok(listener)
    }

    /// Waits for one connection and applies `timeout_secs` to its sends and receives.
    /// Returns the connection and the peer address.
    pub fn accept(&self, timeout_secs: i64) -> Result<(ExoTcp, SocketAddr), i32> {
        let (fd, peer) = loop {
            match net::accept(self.fd) {
                Ok(found) => break found,
                Err(SysError::EINTR) => continue,
                Err(e) => return Err(e.errno()),
            }
        };
        let conn = ExoTcp { fd };
        let tv = Timeval {
            tv_sec: timeout_secs,
            tv_usec: 0,
        };
        net::set_socket_timeout(fd, SO_RCVTIMEO, tv).map_err(errno)?;
        net::set_socket_timeout(fd, SO_SNDTIMEO, tv).map_err(errno)?;
        Ok((conn, peer))
    }
}

impl Drop for ExoTcpListener {
    fn drop(&mut self) {
        // Best effort: nothing useful can be done if close fails during drop.
        let _ = exo_syscall::exofs::close(self.fd);
    }
}

fn errno(e: SysError) -> i32 {
    e.errno()
}

impl Transport for ExoTcp {
    fn send(&mut self, mut data: &[u8]) -> Result<(), i32> {
        while !data.is_empty() {
            match net::sendto(self.fd, data, 0, None) {
                Ok(0) => return Err(SysError::EPIPE.errno()),
                Ok(n) => data = &data[n.min(data.len())..],
                Err(SysError::EINTR) => continue,
                Err(e) => return Err(e.errno()),
            }
        }
        Ok(())
    }

    fn recv(&mut self, buf: &mut [u8]) -> Result<usize, i32> {
        loop {
            match net::recvfrom(self.fd, buf, 0, None) {
                Ok(n) => return Ok(n),
                Err(SysError::EINTR) => continue,
                Err(e) => return Err(e.errno()),
            }
        }
    }
}

impl Drop for ExoTcp {
    fn drop(&mut self) {
        // Best effort: nothing useful can be done if close fails during drop.
        let _ = exo_syscall::exofs::close(self.fd);
    }
}
