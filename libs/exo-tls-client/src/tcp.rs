//! Exo-OS TCP socket transport (`SYS_SOCKET` / `SYS_CONNECT` / `sendto` / `recvfrom`).

use exo_syscall::net::{self, SockAddrIn, Timeval, AF_INET, SOCK_STREAM, SO_RCVTIMEO, SO_SNDTIMEO};
use exo_syscall::SysError;

use crate::client::Transport;

/// A connected IPv4 TCP socket, closed on drop.
#[derive(Debug)]
pub struct ExoTcp {
    fd: i32,
}

impl ExoTcp {
    /// Opens a TCP connection to `addr:port` with `timeout_secs` on every send
    /// and receive, so a silent peer cannot block the caller forever.
    /// Errors are positive errno values (`ETIMEDOUT` = 110 on a stalled peer).
    pub fn connect(addr: [u8; 4], port: u16, timeout_secs: i64) -> Result<Self, i32> {
        let fd = net::socket(AF_INET, SOCK_STREAM, 0).map_err(errno)?;
        let sa = SockAddrIn {
            sin_family: AF_INET as u16,
            sin_port: port.to_be(),
            sin_addr: addr,
            sin_zero: [0; 8],
        };
        let sock = Self { fd };
        let tv = Timeval {
            tv_sec: timeout_secs,
            tv_usec: 0,
        };
        net::set_socket_timeout(fd, SO_RCVTIMEO, tv).map_err(errno)?;
        net::set_socket_timeout(fd, SO_SNDTIMEO, tv).map_err(errno)?;
        net::connect(fd, &sa).map_err(errno)?;
        Ok(sock)
    }
}

/// A listening IPv4 TCP socket, closed on drop.
#[derive(Debug)]
pub struct ExoTcpListener {
    fd: i32,
}

impl ExoTcpListener {
    /// Listens on `0.0.0.0:port`.
    pub fn bind(port: u16, backlog: i32) -> Result<Self, i32> {
        let fd = net::socket(AF_INET, SOCK_STREAM, 0).map_err(errno)?;
        let listener = Self { fd };
        let sa = SockAddrIn {
            sin_family: AF_INET as u16,
            sin_port: port.to_be(),
            sin_addr: [0; 4],
            sin_zero: [0; 8],
        };
        net::bind(fd, &sa).map_err(errno)?;
        net::listen(fd, backlog).map_err(errno)?;
        Ok(listener)
    }

    /// Waits for one connection and applies `timeout_secs` to its sends and receives.
    /// Returns the connection and the peer address.
    pub fn accept(&self, timeout_secs: i64) -> Result<(ExoTcp, [u8; 4], u16), i32> {
        let mut peer = SockAddrIn {
            sin_family: 0,
            sin_port: 0,
            sin_addr: [0; 4],
            sin_zero: [0; 8],
        };
        let fd = loop {
            match net::accept(self.fd, Some(&mut peer)) {
                Ok(fd) => break fd,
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
        Ok((conn, peer.sin_addr, u16::from_be(peer.sin_port)))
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
