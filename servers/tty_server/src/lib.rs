#![no_std]

//! # exo-tty-server — Stratum 1 TTY Line Discipline & Foreground Session Server (Endpoint `12`)
//!
//! Mediates `/dev/pts/0` line discipline (canonical/raw mode, echo, Ctrl+C/Ctrl+D/Ctrl+L,
//! ANSI navigation escape sequences), bounded pending-reader wakeups, and Zero-Trust
//! confinement without heap allocation or aliased global `UnsafeCell` borrows.

pub mod protocol;

use exo_syscall_abi as syscall;
use exo_tty::{LineDiscipline, LineEvent, Signal};
use protocol::{
    decode_tty_request, make_reply, parse_raw_call, validate_reply_endpoint, EINTR, ENOTTY,
    IOCTL_TCGETS, IOCTL_TCSETS, IOCTL_TCSETSF, IOCTL_TCSETSW, IOCTL_TIOCSPGRP, LINE_OUT_MAX,
    RAW_CALL_MAGIC, SIGINT, SIGNAL_EOF, TTY_MSG_HEARTBEAT, TTY_MSG_STATS,
};

pub const MAX_PENDING_READS: usize = 4;

/// Kernel/IPC side-effect abstraction so `TtyService` is 100% testable in host unit tests.
pub trait TtyOps {
    fn console_write(&mut self, bytes: &[u8]);
    fn play_bell(&mut self);
    fn send_signal(&mut self, pid: u32, sig: u32) -> i64;
    /// To all the processes of the group in front.
    fn send_group_signal(&mut self, group: u32, sig: u32) -> i64;
    fn send_raw_call_reply(&mut self, reply_ep: u64, cookie: u64, reply: &syscall::TtyReply) -> i64;
    fn send_tty_reply(&mut self, sender_pid: u32, reply_ep: u64, reply: &syscall::TtyReply) -> i64;
    fn peer_class(&self, pid: u32) -> u8;
    fn peer_restrictions(&self, pid: u32) -> u32;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PendingRead {
    pub header: protocol::RawCallHeader,
    pub sender_pid: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TtyStatsSnapshot {
    pub ready_len: usize,
    pub pending_reads: usize,
    pub foreground_pid: u32,
    pub echo_enabled: bool,
    pub canonical_enabled: bool,
    pub bell_count: u32,
    pub denied_requests: u32,
}

/// Returns `true` iff `pid` with attested `class` is an unprivileged interactive process
/// eligible to hold TTY foreground ownership and receive `Ctrl+C` (`SIGINT`).
///
/// Explicitly protects PID `<= 2` (`init_server`, `ipc_router`) and ALL Ring 1 / Stratum 1
/// & Stratum 2 system servers (even after respawn with arbitrary PID `> 19`).
#[inline]
pub const fn is_unprivileged_foreground_target(pid: u32, class: u8) -> bool {
    pid > 2 && matches!(class, syscall::SVC_UNKNOWN | syscall::SVC_EXOSH)
}

/// Returns `true` iff `(sender_pid, sender_class)` is authorized to inject raw TTY input
/// bytes via `TTY_MSG_INPUT_BYTE`.
#[inline]
pub const fn is_input_injector_class(sender_pid: u32, sender_class: u8) -> bool {
    sender_pid == 1
        || matches!(
            sender_class,
            syscall::SVC_INIT_SERVER
                | syscall::SVC_INPUT_SERVER
                | syscall::SVC_PS2_DRIVER
                | syscall::SVC_FB_SERVER
                | syscall::SVC_TTY_SERVER
        )
}

/// Returns `true` iff `(sender_pid, sender_class)` is a session/foreground manager.
#[inline]
pub const fn is_session_manager(sender_pid: u32, sender_class: u8) -> bool {
    sender_pid == 1
        || matches!(
            sender_class,
            syscall::SVC_INIT_SERVER
                | syscall::SVC_EXO_SHIELD
                | syscall::SVC_EXOSH
                | syscall::SVC_TTY_SERVER
        )
}

/// Returns `true` iff `(sender_pid, sender_class)` is a Stratum 1 supervisor.
#[inline]
pub const fn is_supervisor(sender_pid: u32, sender_class: u8) -> bool {
    sender_pid == 1
        || matches!(
            sender_class,
            syscall::SVC_INIT_SERVER | syscall::SVC_EXO_SHIELD
        )
}

/// Self-contained Stratum 1 TTY state (no re-entrant global `UnsafeCell` aliasing).
pub struct TtyService {
    line: LineDiscipline,
    ready: [u8; LINE_OUT_MAX],
    ready_len: usize,
    pending_reads: [Option<PendingRead>; MAX_PENDING_READS],
    pending_reads_count: usize,
    foreground_pid: u32,
    bell_count: u32,
    denied_requests: u32,
}

impl TtyService {
    pub const fn new() -> Self {
        Self {
            line: LineDiscipline::new(),
            ready: [0; LINE_OUT_MAX],
            ready_len: 0,
            pending_reads: [None; MAX_PENDING_READS],
            pending_reads_count: 0,
            foreground_pid: 0,
            bell_count: 0,
            denied_requests: 0,
        }
    }

    pub fn record_denied(&mut self) {
        self.denied_requests = self.denied_requests.saturating_add(1);
    }

    #[inline]
    pub fn mode_bits(&self) -> u32 {
        (self.line.is_echo() as u32) | ((self.line.is_canonical() as u32) << 1)
    }

    pub fn stats_snapshot(&self) -> TtyStatsSnapshot {
        TtyStatsSnapshot {
            ready_len: self.ready_len,
            pending_reads: self.pending_reads_count,
            foreground_pid: self.foreground_pid,
            echo_enabled: self.line.is_echo(),
            canonical_enabled: self.line.is_canonical(),
            bell_count: self.bell_count,
            denied_requests: self.denied_requests,
        }
    }

    fn take_ready_line(&mut self) -> Option<syscall::TtyReply> {
        let n = self.ready_len;
        if n == 0 {
            return None;
        }
        let mut data = [0u8; LINE_OUT_MAX];
        data[..n].copy_from_slice(&self.ready[..n]);
        self.ready[..n].fill(0);
        self.ready_len = 0;
        Some(syscall::TtyReply {
            status: 0,
            signal: 0,
            len: n as u32,
            data,
        })
    }

    fn push_pending_read(&mut self, entry: PendingRead) -> bool {
        if self.pending_reads_count >= MAX_PENDING_READS {
            return false;
        }
        self.pending_reads[self.pending_reads_count] = Some(entry);
        self.pending_reads_count += 1;
        true
    }

    fn pop_pending_read(&mut self) -> Option<PendingRead> {
        if self.pending_reads_count == 0 {
            return None;
        }
        let head = self.pending_reads[0].take();
        let mut i = 0usize;
        while i + 1 < MAX_PENDING_READS {
            self.pending_reads[i] = self.pending_reads[i + 1].take();
            i += 1;
        }
        self.pending_reads_count -= 1;
        head
    }

    /// Delivers the ready line to the first live blocked reader; skips expired/dead
    /// ephemeral readers and restores the line to `self.ready` if no live reader accepts it.
    fn complete_pending_read_with<O: TtyOps>(&mut self, ops: &mut O) {
        if self.pending_reads_count == 0 || self.ready_len == 0 {
            return;
        }
        let Some(response) = self.take_ready_line() else {
            return;
        };
        while let Some(pending) = self.pop_pending_read() {
            let rc = ops.send_raw_call_reply(
                pending.header.reply_ep,
                pending.header.cookie,
                &response,
            );
            if rc >= 0 {
                return;
            }
            // Expired ephemeral mailbox (`ENOENT`/`ESRCH`/`EACCES`): try next pending reader.
        }
        // No live pending reader succeeded: restore line so typed input is not lost.
        let n = (response.len as usize).min(LINE_OUT_MAX);
        self.ready[..n].copy_from_slice(&response.data[..n]);
        self.ready_len = n;
    }

    /// Wakes the head blocked reader on `Ctrl+D` (`EOF`) with `status = 0, signal = 4, len = 0`.
    fn wake_pending_read_eof_with<O: TtyOps>(&mut self, ops: &mut O) {
        let mut eof_reply = syscall::TtyReply::zeroed();
        eof_reply.status = 0;
        eof_reply.signal = SIGNAL_EOF;
        eof_reply.len = 0;
        while let Some(pending) = self.pop_pending_read() {
            let rc = ops.send_raw_call_reply(
                pending.header.reply_ep,
                pending.header.cookie,
                &eof_reply,
            );
            if rc >= 0 {
                return;
            }
        }
    }

    /// Processes a single incoming keyboard byte through the line discipline.
    pub fn handle_input_with<O: TtyOps>(&mut self, ops: &mut O, byte: u8) -> syscall::TtyReply {
        // Preserve `exosh` interactive raw+noecho mode (where `exosh` reads `input_server`
        // directly and no child is blocked on `tty_server`).
        if !self.line.is_canonical() && !self.line.is_echo() && self.pending_reads_count == 0 {
            return make_reply(0, 0, &[]);
        }
        let event = self.line.input_byte(byte);
        match event {
            Some(LineEvent::LineReady { len }) => {
                let is_canon = self.line.is_canonical();
                let mut tmp = [0u8; LINE_OUT_MAX];
                let copied = self.line.take_line(&mut tmp).len();
                let n = core::cmp::min(copied, core::cmp::min(len, LINE_OUT_MAX));
                let rem = LINE_OUT_MAX.saturating_sub(self.ready_len);
                let to_copy = n.min(rem);
                let start = self.ready_len;
                self.ready[start..start + to_copy].copy_from_slice(&tmp[..to_copy]);
                self.ready_len += to_copy;
                if is_canon {
                    ops.console_write(b"\n");
                }
                self.complete_pending_read_with(ops);
                make_reply(0, 0, &[])
            }
            Some(LineEvent::Signal(Signal::Interrupt)) => {
                if self.foreground_pid != 0 || self.pending_reads_count > 0 {
                    ops.console_write(b"^C\n");
                }
                self.ready[..self.ready_len].fill(0);
                self.ready_len = 0;

                let mut int_reply = syscall::TtyReply::zeroed();
                int_reply.status = EINTR;
                int_reply.signal = SIGINT;

                let mut signaled_pids = [0u32; MAX_PENDING_READS + 1];
                let mut signaled_count = 0usize;

                // Wake ALL blocked readers with `-EINTR`. The group in front gets its signal below, once; without one,
                // each reader gets at most one.
                let fg = self.foreground_pid;
                while let Some(pending) = self.pop_pending_read() {
                    let _ = ops.send_raw_call_reply(
                        pending.header.reply_ep,
                        pending.header.cookie,
                        &int_reply,
                    );
                    let pid = pending.sender_pid;
                    let already = signaled_pids[..signaled_count].contains(&pid);
                    if fg == 0
                        && !already
                        && is_unprivileged_foreground_target(pid, ops.peer_class(pid))
                    {
                        let _ = ops.send_signal(pid, SIGINT);
                        if signaled_count < signaled_pids.len() {
                            signaled_pids[signaled_count] = pid;
                            signaled_count += 1;
                        }
                    }
                }

                if fg != 0 {
                    if is_unprivileged_foreground_target(fg, ops.peer_class(fg)) {
                        let rc = ops.send_group_signal(fg, SIGINT);
                        if rc == syscall::ESRCH || rc == syscall::ENOENT {
                            self.foreground_pid = 0;
                        }
                    } else {
                        self.foreground_pid = 0;
                    }
                }
                make_reply(0, SIGINT, &[])
            }
            Some(LineEvent::Signal(Signal::EndOfFile)) => {
                ops.console_write(b"^D\n");
                self.wake_pending_read_eof_with(ops);
                make_reply(0, SIGNAL_EOF, &[])
            }
            Some(LineEvent::Echo(ch)) => {
                if self.line.is_echo() {
                    ops.console_write(&[ch]);
                }
                if !self.line.is_canonical() && self.ready_len < LINE_OUT_MAX {
                    self.ready[self.ready_len] = ch;
                    self.ready_len += 1;
                    self.complete_pending_read_with(ops);
                }
                make_reply(0, 0, &[ch])
            }
            Some(LineEvent::Backspace) => {
                if self.line.is_echo() {
                    ops.console_write(b"\x08 \x08");
                }
                make_reply(0, 0, b"\x08 \x08")
            }
            Some(LineEvent::ClearScreen) => {
                if self.line.is_echo() {
                    ops.console_write(b"\x0c");
                }
                make_reply(0, 0, b"\x0c")
            }
            Some(LineEvent::Bell) => {
                self.bell_count = self.bell_count.saturating_add(1);
                ops.play_bell();
                make_reply(0, 0, &[])
            }
            None => make_reply(0, 0, &[]),
        }
    }

    /// Translates an `InputEventWire` from `input_server` into line-discipline bytes
    /// (ASCII characters and ANSI navigation escape sequences).
    pub fn handle_input_event_with<O: TtyOps>(
        &mut self,
        ops: &mut O,
        event: syscall::InputEventWire,
    ) {
        if event.device != syscall::INPUT_DEVICE_KEYBOARD
            || event.state != syscall::INPUT_KEY_PRESSED
        {
            return;
        }
        if event.ascii != 0 {
            let _ = self.handle_input_with(ops, event.ascii);
            return;
        }
        let seq: &[u8] = match event.code {
            0x0052 => b"\x1b[A",  // UP
            0x0051 => b"\x1b[B",  // DOWN
            0x004F => b"\x1b[C",  // RIGHT
            0x0050 => b"\x1b[D",  // LEFT
            0x004A => b"\x1b[H",  // HOME
            0x004D => b"\x1b[F",  // END
            0x004C => b"\x1b[3~", // DELETE
            _ => return,
        };
        let mut i = 0usize;
        while i < seq.len() {
            let _ = self.handle_input_with(ops, seq[i]);
            i += 1;
        }
    }

    /// Handles an authenticated `TtyRequest` (from either Ring 0 `RawCall` or direct IPC).
    ///
    /// Returns `Some(reply)` for immediate responses, or `None` when a canonical `RawCall`
    /// `TTY_MSG_READ_LINE` was queued in `pending_reads` for deferred completion.
    pub fn dispatch_request_with<O: TtyOps>(
        &mut self,
        ops: &mut O,
        req: &syscall::TtyRequest,
        available_data: usize,
        raw_header: Option<protocol::RawCallHeader>,
    ) -> Option<syscall::TtyReply> {
        let sender_pid = req.sender_pid;
        if sender_pid == 0 {
            self.record_denied();
            return Some(make_reply(syscall::EACCES, 0, &[]));
        }

        if raw_header.is_none() && !validate_reply_endpoint(sender_pid, req.reply_endpoint) {
            self.record_denied();
            return Some(make_reply(syscall::EPERM, 0, &[]));
        }

        let restrictions = ops.peer_restrictions(sender_pid);
        if (restrictions & syscall::EXO_RESTRICT_SANDBOX_FULL) != 0 {
            self.record_denied();
            return Some(make_reply(syscall::EPERM, 0, &[]));
        }

        if req.msg_type == TTY_MSG_HEARTBEAT {
            let signal = self.mode_bits() | ((self.pending_reads_count as u32) << 8);
            return Some(syscall::TtyReply {
                status: 0,
                signal,
                len: self.ready_len as u32,
                data: [0; LINE_OUT_MAX],
            });
        }

        if (restrictions & syscall::EXO_RESTRICT_NO_RING1_CRITICAL_IPC) != 0 {
            self.record_denied();
            return Some(make_reply(syscall::EPERM, 0, &[]));
        }

        let sender_class = ops.peer_class(sender_pid);

        match req.msg_type {
            syscall::TTY_MSG_INPUT_BYTE => {
                if !is_input_injector_class(sender_pid, sender_class) {
                    self.record_denied();
                    return Some(make_reply(syscall::EPERM, 0, &[]));
                }
                if req.a > u8::MAX as u64 {
                    return Some(make_reply(syscall::EINVAL, 0, &[]));
                }
                Some(self.handle_input_with(ops, req.a as u8))
            }
            syscall::TTY_MSG_READ_LINE => {
                if let Some(header) = raw_header {
                    // The kernel only lets the programs in front ask: see `tty_bridge.rs`.
                    if let Some(response) = self.take_ready_line() {
                        return Some(response);
                    }
                    if self.line.is_canonical()
                        && self.push_pending_read(PendingRead { header, sender_pid })
                    {
                        return None;
                    }
                    Some(make_reply(syscall::EAGAIN, 0, &[]))
                } else {
                    Some(
                        self.take_ready_line()
                            .unwrap_or_else(|| make_reply(syscall::EAGAIN, 0, &[])),
                    )
                }
            }
            syscall::TTY_MSG_WRITE => {
                let n = (req.a as usize).min(available_data).min(LINE_OUT_MAX);
                let slice = &req.data[..n];
                let mut has_bell = false;
                let mut i = 0usize;
                while i < n {
                    if slice[i] == 0x07 {
                        has_bell = true;
                        break;
                    }
                    i += 1;
                }
                if has_bell {
                    self.bell_count = self.bell_count.saturating_add(1);
                    ops.play_bell();
                }
                ops.console_write(slice);
                Some(make_reply(0, 0, slice))
            }
            syscall::TTY_MSG_IOCTL => match req.a {
                IOCTL_TCGETS => Some(make_reply(0, self.mode_bits(), &[])),
                IOCTL_TCSETS | IOCTL_TCSETSW | IOCTL_TCSETSF => {
                    if req.b > 3 {
                        return Some(make_reply(syscall::EINVAL, 0, &[]));
                    }
                    self.line.set_echo((req.b & 1) != 0);
                    self.line.set_canonical((req.b & 2) != 0);
                    self.ready[..self.ready_len].fill(0);
                    self.ready_len = 0;
                    let mut tmp = [0u8; LINE_OUT_MAX];
                    let _ = self.line.take_line(&mut tmp);
                    Some(make_reply(0, 0, &[]))
                }
                IOCTL_TIOCSPGRP => {
                    if req.b > u32::MAX as u64 {
                        return Some(make_reply(syscall::EINVAL, 0, &[]));
                    }
                    let target = req.b as u32;
                    let session_mgr = is_session_manager(sender_pid, sender_class);
                    if target == 0 {
                        if session_mgr
                            || self.foreground_pid == 0
                            || self.foreground_pid == sender_pid
                        {
                            self.foreground_pid = 0;
                            Some(make_reply(0, 0, &[]))
                        } else {
                            self.record_denied();
                            Some(make_reply(syscall::EPERM, 0, &[]))
                        }
                    } else {
                        let target_class = ops.peer_class(target);
                        if !is_unprivileged_foreground_target(target, target_class) {
                            self.record_denied();
                            return Some(make_reply(syscall::EPERM, 0, &[]));
                        }
                        if target == sender_pid || session_mgr {
                            self.foreground_pid = target;
                            Some(make_reply(0, 0, &[]))
                        } else {
                            self.record_denied();
                            Some(make_reply(syscall::EPERM, 0, &[]))
                        }
                    }
                }
                _ => Some(make_reply(ENOTTY, 0, &[])),
            },
            TTY_MSG_STATS => {
                if !is_supervisor(sender_pid, sender_class) {
                    self.record_denied();
                    return Some(make_reply(syscall::EPERM, 0, &[]));
                }
                let s = self.stats_snapshot();
                let packed_status = ((s.ready_len as u64) & 0xFFFF)
                    | (((s.pending_reads as u64) & 0xFFFF) << 16)
                    | ((s.foreground_pid as u64) << 32);
                let packed_signal =
                    self.mode_bits() | ((s.bell_count.min(0x3FFF_FFFF)) << 2);
                Some(syscall::TtyReply {
                    status: packed_status as i64,
                    signal: packed_signal,
                    len: s.denied_requests,
                    data: [0; LINE_OUT_MAX],
                })
            }
            _ => Some(make_reply(syscall::EINVAL, 0, &[])),
        }
    }

    /// Dispatches a raw IPC byte frame (either a Ring 0 `RawCallHeader` envelope or a
    /// bare `TtyRequest`), enforcing anti-spoofing before transmitting any reply.
    pub fn dispatch_frame_with<O: TtyOps>(&mut self, ops: &mut O, bytes: &[u8]) {
        if bytes.len() >= 4
            && u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) == RAW_CALL_MAGIC
        {
            let Some((header, payload)) = parse_raw_call(bytes) else {
                // Forged or malformed `RawCallHeader` (e.g. non-ephemeral `reply_ep`):
                // silently drop with zero reply to prevent cross-PID mailbox injection.
                self.record_denied();
                return;
            };
            let Some((req, avail)) = decode_tty_request(payload) else {
                let err = make_reply(syscall::EINVAL, 0, &[]);
                let _ = ops.send_raw_call_reply(header.reply_ep, header.cookie, &err);
                return;
            };
            if let Some(reply) = self.dispatch_request_with(ops, &req, avail, Some(header)) {
                let _ = ops.send_raw_call_reply(header.reply_ep, header.cookie, &reply);
            }
            return;
        }

        let Some((req, avail)) = decode_tty_request(bytes) else {
            self.record_denied();
            return;
        };
        if req.sender_pid == 0 || !validate_reply_endpoint(req.sender_pid, req.reply_endpoint) {
            self.record_denied();
            return;
        }
        if let Some(reply) = self.dispatch_request_with(ops, &req, avail, None) {
            if req.reply_endpoint != 0 {
                let _ = ops.send_tty_reply(req.sender_pid, req.reply_endpoint, &reply);
            }
        }
    }
}

impl Default for TtyService {
    fn default() -> Self {
        Self::new()
    }
}
