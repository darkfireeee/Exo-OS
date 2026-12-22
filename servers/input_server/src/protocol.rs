//! Canonical IPC transport, reply-endpoint anti-spoofing, and event validation
//! helpers for `input_server` (Stratum 1, endpoint `11`).

use core::sync::atomic::{AtomicU32, Ordering};
use exo_syscall_abi as syscall;

pub const SERVER_ENDPOINT_ID: u64 = syscall::INPUT_SERVER_ENDPOINT;
/// Must stay even so bit 0 carries only `IPC_FLAG_TIMEOUT`.
pub const IPC_RECV_TIMEOUT_MS: u64 = 5_000;
/// Bounded timeout for synchronous control-plane replies (bit 1 clear).
pub const IPC_REPLY_TIMEOUT_MS: u64 = 12;
/// Bounded timeout for asynchronous subscriber event delivery (bit 1 clear).
pub const IPC_DELIVER_TIMEOUT_MS: u64 = 4;

/// Supervisor telemetry opcode (next sequential opcode after `INPUT_MSG_GRAB_KBD = 0x125`).
pub const INPUT_MSG_STATS: u32 = 0x126;

/// Minimum wire frame sizes for `InputRequest` (`#[repr(C)]`, 8-byte aligned -> 32 B total,
/// with `InputEventWire` ending at byte 28 before 4 bytes of trailing struct padding).
pub const INPUT_REQ_MIN_HEADER_SIZE: usize = core::mem::offset_of!(syscall::InputRequest, reply_endpoint);
pub const INPUT_REQ_ENDPOINT_SIZE: usize = core::mem::offset_of!(syscall::InputRequest, event);
pub const INPUT_REQ_EVENT_END_SIZE: usize =
    INPUT_REQ_ENDPOINT_SIZE + core::mem::size_of::<syscall::InputEventWire>();
pub const INPUT_REQ_FULL_SIZE: usize = core::mem::size_of::<syscall::InputRequest>();

const _: () = assert!(INPUT_REQ_MIN_HEADER_SIZE == 8);
const _: () = assert!(INPUT_REQ_ENDPOINT_SIZE == 16);
const _: () = assert!(INPUT_REQ_EVENT_END_SIZE == 28);
const _: () = assert!(INPUT_REQ_FULL_SIZE == 32);
const _: () = assert!(core::mem::size_of::<syscall::InputReply>() == 32);

/// Allowed modifier bitmask for `InputEventWire::modifiers`.
pub const VALID_MODIFIERS_MASK: u8 =
    syscall::INPUT_MOD_SHIFT | syscall::INPUT_MOD_CTRL | syscall::INPUT_MOD_ALT | syscall::INPUT_MOD_META;

static RUNTIME_PID: AtomicU32 = AtomicU32::new(0);

#[inline]
pub const fn reply_error(status: i64, queue_depth: u32) -> syscall::InputReply {
    syscall::InputReply {
        status,
        event: syscall::InputEventWire {
            device: 0,
            state: 0,
            code: 0,
            value: 0,
            ascii: 0,
            modifiers: 0,
            _pad: [0; 4],
        },
        queue_depth,
        _pad: [0; 4],
    }
}

#[inline]
pub const fn reply_ok(event: syscall::InputEventWire, queue_depth: u32) -> syscall::InputReply {
    syscall::InputReply {
        status: 0,
        event,
        queue_depth,
        _pad: [0; 4],
    }
}

/// Extracts the owning PID encoded in a canonical endpoint (`(pid << 32) | chan` or raw `pid`).
#[inline]
pub const fn endpoint_owner_pid(endpoint: u64) -> u32 {
    if endpoint == 0 {
        return 0;
    }
    let hi = (endpoint >> 32) as u32;
    if hi != 0 {
        hi
    } else if endpoint <= u32::MAX as u64 {
        endpoint as u32
    } else {
        0
    }
}

/// Validates that `reply_endpoint` belongs to `sender_pid` (or is `0` for fire-and-forget).
///
/// Prevents a malicious caller from spoofing another service's mailbox (e.g. `init_server`
/// endpoint `1` or `fb_server` endpoint `20`) to inject forged `InputReply` packets.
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

/// Validates wire fields of an incoming `InputEventWire` before queuing or broadcasting.
#[inline]
pub const fn validate_input_event(ev: &syscall::InputEventWire) -> bool {
    let valid_device = ev.device == syscall::INPUT_DEVICE_KEYBOARD
        || ev.device == syscall::INPUT_DEVICE_MOUSE;
    let valid_state = ev.state == syscall::INPUT_KEY_RELEASED
        || ev.state == syscall::INPUT_KEY_PRESSED;
    let valid_mods = (ev.modifiers & !VALID_MODIFIERS_MASK) == 0;
    valid_device && valid_state && valid_mods
}

/// Returns the cached runtime PID of `input_server`, querying `SYS_GETPID` once.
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

/// Receives the next `InputRequest` on endpoint `11`, zeroing `req` first to eliminate
/// stale payload leakage across consecutive callers.
///
/// Returns `Ok(Some(received_bytes))` on valid header length, `Ok(None)` on timeout,
/// or `Err(errno)` on short frame or IPC error.
pub fn recv_request(req: &mut syscall::InputRequest) -> Result<Option<usize>, i64> {
    *req = syscall::InputRequest::default();
    // SAFETY: `req` is a valid mutable stack `InputRequest` bounded by its exact size.
    let rc = unsafe {
        syscall::syscall4(
            syscall::SYS_IPC_RECV,
            SERVER_ENDPOINT_ID,
            req as *mut syscall::InputRequest as u64,
            INPUT_REQ_FULL_SIZE as u64,
            syscall::IPC_FLAG_TIMEOUT | IPC_RECV_TIMEOUT_MS,
        )
    };
    if rc == syscall::ETIMEDOUT {
        return Ok(None);
    }
    if rc < 0 {
        return Err(rc);
    }
    let received = (rc as usize).min(INPUT_REQ_FULL_SIZE);
    if received < INPUT_REQ_MIN_HEADER_SIZE {
        return Err(syscall::EINVAL);
    }
    Ok(Some(received))
}

/// Sends a bounded non-deadlocking `InputReply` (`ipc_send_timeout_flags`, bit 1 clear).
pub fn send_input_reply(endpoint: u64, reply: &syscall::InputReply, timeout_ms: u64) -> i64 {
    if endpoint == 0 {
        return 0;
    }
    let flags = syscall::ipc_send_timeout_flags(timeout_ms);
    // SAFETY: `reply` points to a valid `InputReply` for the duration of `SYS_IPC_SEND`.
    unsafe {
        syscall::syscall6(
            syscall::SYS_IPC_SEND,
            endpoint,
            reply as *const syscall::InputReply as u64,
            core::mem::size_of::<syscall::InputReply>() as u64,
            flags,
            0,
            0,
        )
    }
}
