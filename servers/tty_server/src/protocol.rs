//! Canonical IPC wire transport, `RawCallHeader` validation, and reply-endpoint
//! anti-spoofing for `tty_server` (Stratum 1, endpoint `12`).

use core::sync::atomic::{AtomicU32, Ordering};
use exo_syscall_abi as syscall;

pub const SERVER_ENDPOINT_ID: u64 = syscall::TTY_SERVER_ENDPOINT;
pub const LINE_OUT_MAX: usize = syscall::TTY_LINE_MAX;
pub const TTY_INPUT_STREAM_CHANNEL: u64 = 0x5454_5902;

/// Must stay even so bit 0 carries only `IPC_FLAG_TIMEOUT`.
pub const TTY_RECV_TIMEOUT_MS: u64 = 20;
/// Bounded timeout for synchronous control/RPC replies (bit 1 clear).
pub const IPC_REPLY_TIMEOUT_MS: u64 = 12;
/// Bounded timeout for `fb_server` and `audio_server` notifications (bit 1 clear).
pub const IPC_PEER_TIMEOUT_MS: u64 = 4;
/// Bounded timeout for attaching to `input_server` (bit 1 clear).
pub const IPC_ATTACH_TIMEOUT_MS: u64 = 20;

/// Kernel `ipc::rpc::raw` call envelope magic (`"EXOC"`).
pub const RAW_CALL_MAGIC: u32 = 0x4558_4F43;

/// Extra control-plane opcodes (non-colliding with `TTY_MSG_* = 0x130..=0x133`).
pub const TTY_MSG_HEARTBEAT: u32 = 0x134;
pub const TTY_MSG_STATS: u32 = 0x135;

/// Standard ioctl request codes supported by `tty_server` and `kernel/fs_bridge`.
pub const IOCTL_TCGETS: u64 = 0x5401;
pub const IOCTL_TCSETS: u64 = 0x5402;
pub const IOCTL_TCSETSW: u64 = 0x5403;
pub const IOCTL_TCSETSF: u64 = 0x5404;
pub const IOCTL_TIOCSPGRP: u64 = 0x5410;

/// POSIX errno / signal constants matching `kernel/src/syscall/errno.rs`.
pub const EINTR: i64 = -4;
pub const ENOTTY: i64 = -25;
pub const SIGINT: u32 = 2;
pub const SIGNAL_EOF: u32 = 4;

/// Kernel `call_raw` envelope header prepended before `TtyRequest` by Ring 0 `fs_bridge`.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RawCallHeader {
    pub magic: u32,
    pub payload_len: u32,
    pub cookie: u64,
    pub reply_ep: u64,
}

pub const RAW_CALL_HEADER_SIZE: usize = core::mem::size_of::<RawCallHeader>();
pub const TTY_REQ_HEADER_SIZE: usize = core::mem::offset_of!(syscall::TtyRequest, data);
pub const TTY_REQ_FULL_SIZE: usize = core::mem::size_of::<syscall::TtyRequest>();
pub const TTY_REPLY_SIZE: usize = core::mem::size_of::<syscall::TtyReply>();

const _: () = assert!(RAW_CALL_HEADER_SIZE == 24);
const _: () = assert!(TTY_REQ_HEADER_SIZE == 32);
const _: () = assert!(TTY_REQ_FULL_SIZE == 216);
const _: () = assert!(TTY_REPLY_SIZE == 200);
const _: () = assert!(RAW_CALL_HEADER_SIZE + TTY_REPLY_SIZE <= syscall::IPC_KERNEL_MAX_MSG_SIZE);

static RUNTIME_PID: AtomicU32 = AtomicU32::new(0);

#[inline]
pub fn make_reply(status: i64, signal: u32, data: &[u8]) -> syscall::TtyReply {
    let mut out = [0u8; LINE_OUT_MAX];
    let n = core::cmp::min(data.len(), LINE_OUT_MAX);
    out[..n].copy_from_slice(&data[..n]);
    syscall::TtyReply {
        status,
        signal,
        len: n as u32,
        data: out,
    }
}

/// Returns `true` iff `endpoint` is a Ring 0 single-use ephemeral reply endpoint
/// allocated by `kernel/src/ipc/rpc/raw.rs` (bit 63 set).
#[inline]
pub const fn is_kernel_ephemeral_reply_endpoint(endpoint: u64) -> bool {
    (endpoint & (1u64 << 63)) != 0
}

/// Validates that a direct userspace `reply_endpoint` belongs to `sender_pid` (or is `0`).
///
/// Prevents cross-PID reply injection into static Ring 1 endpoints (`init_server = 1`,
/// `fb_server = 20`, etc.).
#[inline]
pub const fn validate_reply_endpoint(sender_pid: u32, reply_endpoint: u64) -> bool {
    if reply_endpoint == 0 {
        return true;
    }
    if sender_pid == 0 {
        return false;
    }
    let hi_pid = (reply_endpoint >> 32) as u32;
    if hi_pid != 0 {
        hi_pid == sender_pid
    } else {
        reply_endpoint == sender_pid as u64
    }
}

/// Parses a `RawCallHeader` framing a Ring 0 `call_raw` payload.
///
/// Enforces exact `RAW_CALL_MAGIC`, non-truncated `payload_len`, non-zero `cookie`,
/// and bit-63 kernel ephemeral `reply_ep` so forged frames cannot redirect replies to
/// static Ring 1 mailboxes.
pub fn parse_raw_call(bytes: &[u8]) -> Option<(RawCallHeader, &[u8])> {
    if bytes.len() < RAW_CALL_HEADER_SIZE {
        return None;
    }
    let magic = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    if magic != RAW_CALL_MAGIC {
        return None;
    }
    let payload_len = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]) as usize;
    let cookie = u64::from_le_bytes([
        bytes[8], bytes[9], bytes[10], bytes[11], bytes[12], bytes[13], bytes[14], bytes[15],
    ]);
    let reply_ep = u64::from_le_bytes([
        bytes[16], bytes[17], bytes[18], bytes[19], bytes[20], bytes[21], bytes[22], bytes[23],
    ]);
    if cookie == 0 || !is_kernel_ephemeral_reply_endpoint(reply_ep) {
        return None;
    }
    let end = RAW_CALL_HEADER_SIZE.checked_add(payload_len)?;
    if bytes.len() < end {
        return None;
    }
    Some((
        RawCallHeader {
            magic,
            payload_len: payload_len as u32,
            cookie,
            reply_ep,
        },
        &bytes[RAW_CALL_HEADER_SIZE..end],
    ))
}

/// Decodes a `TtyRequest` safely from `bytes` (accepting frames of at least
/// `TTY_REQ_HEADER_SIZE = 32` bytes and returning `(request, available_data_bytes)`).
///
/// Zero-fills trailing bytes beyond `bytes.len()` so stale buffer contents never leak.
pub fn decode_tty_request(bytes: &[u8]) -> Option<(syscall::TtyRequest, usize)> {
    if bytes.len() < TTY_REQ_HEADER_SIZE {
        return None;
    }
    let mut req = syscall::TtyRequest::zeroed();
    req.sender_pid = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    req.msg_type = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
    req.reply_endpoint = u64::from_le_bytes([
        bytes[8], bytes[9], bytes[10], bytes[11], bytes[12], bytes[13], bytes[14], bytes[15],
    ]);
    req.a = u64::from_le_bytes([
        bytes[16], bytes[17], bytes[18], bytes[19], bytes[20], bytes[21], bytes[22], bytes[23],
    ]);
    req.b = u64::from_le_bytes([
        bytes[24], bytes[25], bytes[26], bytes[27], bytes[28], bytes[29], bytes[30], bytes[31],
    ]);
    let available = bytes.len().saturating_sub(TTY_REQ_HEADER_SIZE).min(LINE_OUT_MAX);
    if available > 0 {
        req.data[..available].copy_from_slice(&bytes[TTY_REQ_HEADER_SIZE..TTY_REQ_HEADER_SIZE + available]);
    }
    Some((req, available))
}

/// Returns the cached runtime PID of `tty_server`, querying `SYS_GETPID` once.
pub fn current_pid() -> u32 {
    let cached = RUNTIME_PID.load(Ordering::Acquire);
    if cached != 0 {
        return cached;
    }
    // SAFETY: `SYS_GETPID` is a side-effect-free read-only syscall.
    let pid = unsafe { syscall::syscall0(syscall::SYS_GETPID) };
    if pid > 0 && pid <= u32::MAX as i64 {
        let pid_u32 = pid as u32;
        RUNTIME_PID.store(pid_u32, Ordering::Release);
        pid_u32
    } else {
        0
    }
}

/// Receives the next raw IPC message on endpoint `12`, zeroing `buf` first to eliminate
/// stale trailing bytes across consecutive callers.
pub fn recv_raw_message(buf: &mut [u8; syscall::IPC_KERNEL_MAX_MSG_SIZE]) -> Result<Option<usize>, i64> {
    buf.fill(0);
    // SAFETY: `buf` is a valid mutable byte array bounded by `IPC_KERNEL_MAX_MSG_SIZE`.
    let rc = unsafe {
        syscall::syscall4(
            syscall::SYS_IPC_RECV,
            SERVER_ENDPOINT_ID,
            buf.as_mut_ptr() as u64,
            buf.len() as u64,
            syscall::IPC_FLAG_TIMEOUT | TTY_RECV_TIMEOUT_MS,
        )
    };
    if rc == syscall::ETIMEDOUT {
        return Ok(None);
    }
    if rc < 0 {
        return Err(rc);
    }
    let received = (rc as usize).min(buf.len());
    if received < RAW_CALL_HEADER_SIZE {
        return Err(syscall::EINVAL);
    }
    Ok(Some(received))
}

/// Sends a bounded non-deadlocking `RawCallHeader + TtyReply` response to a validated
/// Ring 0 bit-63 ephemeral reply endpoint.
pub fn send_raw_call_reply(reply_ep: u64, cookie: u64, reply: &syscall::TtyReply) -> i64 {
    if !is_kernel_ephemeral_reply_endpoint(reply_ep) || cookie == 0 {
        return syscall::EPERM;
    }
    let total = RAW_CALL_HEADER_SIZE + TTY_REPLY_SIZE;
    let mut out = [0u8; syscall::IPC_KERNEL_MAX_MSG_SIZE];
    out[0..4].copy_from_slice(&RAW_CALL_MAGIC.to_le_bytes());
    out[4..8].copy_from_slice(&(TTY_REPLY_SIZE as u32).to_le_bytes());
    out[8..16].copy_from_slice(&cookie.to_le_bytes());
    out[16..24].copy_from_slice(&reply_ep.to_le_bytes());
    // SAFETY: `TtyReply` is a `#[repr(C)]` plain-data struct with no padding holes
    // (`status: i64` 8 + `signal: u32` 4 + `len: u32` 4 + `data: [u8; 184]` = 200 bytes).
    let reply_bytes = unsafe {
        core::slice::from_raw_parts(reply as *const syscall::TtyReply as *const u8, TTY_REPLY_SIZE)
    };
    out[RAW_CALL_HEADER_SIZE..total].copy_from_slice(reply_bytes);

    let flags = syscall::ipc_send_timeout_flags(IPC_REPLY_TIMEOUT_MS);
    // SAFETY: `out[..total]` is a valid initialized stack buffer for `SYS_IPC_SEND`.
    unsafe {
        syscall::syscall6(
            syscall::SYS_IPC_SEND,
            reply_ep,
            out.as_ptr() as u64,
            total as u64,
            flags,
            0,
            0,
        )
    }
}

/// Sends a bounded non-deadlocking direct `TtyReply` to a validated PID-owned endpoint.
pub fn send_tty_reply(sender_pid: u32, reply_endpoint: u64, reply: &syscall::TtyReply) -> i64 {
    if reply_endpoint == 0 {
        return 0;
    }
    if !validate_reply_endpoint(sender_pid, reply_endpoint) {
        return syscall::EPERM;
    }
    let flags = syscall::ipc_send_timeout_flags(IPC_REPLY_TIMEOUT_MS);
    // SAFETY: `reply` points to a valid 200-byte `TtyReply` for `SYS_IPC_SEND`.
    unsafe {
        syscall::syscall6(
            syscall::SYS_IPC_SEND,
            reply_endpoint,
            reply as *const syscall::TtyReply as u64,
            TTY_REPLY_SIZE as u64,
            flags,
            0,
            0,
        )
    }
}
