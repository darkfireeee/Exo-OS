//! Canonical IPC transport, reply-endpoint anti-spoofing, and surface bounds
//! constants for `fb_server` (Stratum 1, endpoint `20`).

use core::sync::atomic::{AtomicU32, Ordering};
use exo_syscall_abi as syscall;

pub const SERVER_ENDPOINT_ID: u64 = syscall::FB_SERVER_ENDPOINT;
/// Must stay even so bit 0 carries only `IPC_FLAG_TIMEOUT`.
pub const IPC_RECV_TIMEOUT_MS: u64 = 16;
pub const IPC_REPLY_TIMEOUT_MS: u64 = 12;

/// Fixed `FbRequest` header before `data: [u8; FB_TEXT_MAX]`:
/// `sender_pid (4) + msg_type (4) + reply_endpoint (8) + a (8) + b (8) = 32`.
pub const FB_REQ_HEADER_SIZE: usize = core::mem::offset_of!(syscall::FbRequest, data);

const _: () = assert!(FB_REQ_HEADER_SIZE == 32);

/// Liveness heartbeat opcode (`0`, non-colliding with `FB_MSG_*` `0x140..` and `DISPLAY_OP_*` `0x5001..`).
pub const FB_MSG_HEARTBEAT: u32 = 0;
/// Supervisor/compositor telemetry opcode.
pub const FB_MSG_STATS: u32 = 0x144;

/// Maximum surface dimensions and backing buffer size (32 MiB hard cap).
pub const MAX_SURFACE_WIDTH: u32 = 4096;
pub const MAX_SURFACE_HEIGHT: u32 = 4096;
pub const MAX_SURFACE_BYTES: u64 = 32 * 1024 * 1024;
/// Maximum simultaneous non-root dynamic surfaces owned by a single non-compositor client PID.
pub const MAX_SURFACES_PER_CLIENT: usize = 4;

static RUNTIME_PID: AtomicU32 = AtomicU32::new(0);

#[inline]
pub const fn reply_ok() -> syscall::FbReply {
    syscall::FbReply {
        status: 0,
        len: 0,
        _pad: 0,
    }
}

#[inline]
pub const fn reply_error(status: i64) -> syscall::FbReply {
    syscall::FbReply {
        status,
        len: 0,
        _pad: 0,
    }
}

/// Validates that `reply_endpoint` belongs to `sender_pid` (or is `0` for fire-and-forget).
///
/// Prevents a malicious caller from spoofing another service's mailbox (e.g. `init_server`
/// endpoint `1` or `fb_server` endpoint `20`) to inject forged `FbReply` packets.
#[inline]
pub const fn validate_reply_endpoint(sender_pid: u32, reply_endpoint: u64) -> bool {
    if reply_endpoint == 0 {
        return true;
    }
    if sender_pid == 0 {
        return false;
    }
    let packed_pid = (reply_endpoint >> 32) as u32;
    if packed_pid != 0 {
        packed_pid == sender_pid
    } else {
        reply_endpoint == sender_pid as u64
    }
}

/// Returns the cached runtime PID of `fb_server`, querying `SYS_GETPID` once.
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

/// Receives the next blocking (timed) `FbRequest`, zeroing `req` first to prevent
/// stale trailing bytes from leaking across callers.
///
/// Returns `Ok(Some(received_bytes))` on a valid frame (`>= FB_REQ_HEADER_SIZE`),
/// `Ok(None)` on timeout, or `Err(errno)` on malformed length or IPC error.
pub fn recv_request(req: &mut syscall::FbRequest) -> Result<Option<usize>, i64> {
    *req = syscall::FbRequest::zeroed();
    // SAFETY: `req` is a valid mutable `FbRequest` buffer bounded by its exact size.
    let rc = unsafe {
        syscall::syscall4(
            syscall::SYS_IPC_RECV,
            SERVER_ENDPOINT_ID,
            req as *mut syscall::FbRequest as u64,
            core::mem::size_of::<syscall::FbRequest>() as u64,
            syscall::IPC_FLAG_TIMEOUT | IPC_RECV_TIMEOUT_MS,
        )
    };
    if rc == syscall::ETIMEDOUT {
        return Ok(None);
    }
    if rc < 0 {
        return Err(rc);
    }
    let received = (rc as usize).min(core::mem::size_of::<syscall::FbRequest>());
    if received < FB_REQ_HEADER_SIZE {
        return Err(syscall::EINVAL);
    }
    Ok(Some(received))
}

/// Non-blocking receive used to drain batched frames, zeroing `req` before each read.
pub fn recv_request_nb(req: &mut syscall::FbRequest) -> Result<Option<usize>, i64> {
    *req = syscall::FbRequest::zeroed();
    // SAFETY: `req` is a valid mutable `FbRequest` buffer bounded by its exact size.
    let rc = unsafe {
        syscall::syscall4(
            syscall::SYS_EXO_IPC_RECV_NB,
            SERVER_ENDPOINT_ID,
            req as *mut syscall::FbRequest as u64,
            core::mem::size_of::<syscall::FbRequest>() as u64,
            0,
        )
    };
    if rc == syscall::EAGAIN || rc == syscall::ETIMEDOUT {
        return Ok(None);
    }
    if rc < 0 {
        return Err(rc);
    }
    let received = (rc as usize).min(core::mem::size_of::<syscall::FbRequest>());
    if received < FB_REQ_HEADER_SIZE {
        return Err(syscall::EINVAL);
    }
    Ok(Some(received))
}

/// Sends a bounded non-deadlocking `FbReply` (`12 ms`, bit 1 clear) to a validated
/// `reply_endpoint` owned by `sender_pid`.
pub fn send_fb_reply(sender_pid: u32, reply_endpoint: u64, reply: &syscall::FbReply) -> i64 {
    if reply_endpoint == 0 {
        return 0;
    }
    if !validate_reply_endpoint(sender_pid, reply_endpoint) {
        return syscall::EPERM;
    }
    let flags = syscall::ipc_send_timeout_flags(IPC_REPLY_TIMEOUT_MS);
    // SAFETY: `reply` points to a valid 16-byte `FbReply` for the duration of `SYS_IPC_SEND`.
    unsafe {
        syscall::syscall6(
            syscall::SYS_IPC_SEND,
            reply_endpoint,
            reply as *const syscall::FbReply as u64,
            core::mem::size_of::<syscall::FbReply>() as u64,
            flags,
            0,
            0,
        )
    }
}
