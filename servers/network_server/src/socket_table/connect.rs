//! From an address to a connection.

use exo_syscall_abi as syscall;
use exo_syscall_abi::Ip;
use super::kinds::{MAX_SOCKETS, SocketKind, SocketState};
use super::record::{SocketRecord, SocketSnapshot};
use super::table::{SocketTable, local_for, mix};

impl SocketTable {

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

    pub fn accept(&mut self, owner_pid: u32, handle: u32) -> Result<SocketSnapshot, i64> {
        let idx = self.lookup_owned(owner_pid, handle)?;
        if self.sockets[idx].state != SocketState::Listening {
            return Err(syscall::EINVAL);
        }
        Err(syscall::EAGAIN)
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
