//! IPC wire protocol, endpoint registration, and bounded request/reply helpers
//! for `device_server` (Stratum 1, endpoint `6`).

use core::sync::atomic::{AtomicU32, Ordering};
use exo_syscall_abi as syscall;

pub const SERVER_ENDPOINT_ID: u64 = 6;
pub const IPC_RECV_TIMEOUT_MS: u64 = 5_000;
pub const IPC_REPLY_TIMEOUT_MS: u64 = 12;

pub const DEVICE_MSG_HEARTBEAT: u32 = 0;
pub const DEVICE_MSG_REGISTER_DEVICE: u32 = 1;
pub const DEVICE_MSG_CLAIM: u32 = 2;
pub const DEVICE_MSG_RELEASE: u32 = 3;
pub const DEVICE_MSG_FAULT: u32 = 4;
pub const DEVICE_MSG_EVENT_POLL: u32 = 5;
pub const DEVICE_MSG_POWER_SET: u32 = 6;
pub const DEVICE_MSG_QUERY: u32 = 7;
pub const DEVICE_MSG_STATS: u32 = 8;

/// `DEVICE_MSG_REGISTER_DEVICE` flag: invoke `SYS_PCI_SET_TOPOLOGY(bdf, parent_bdf, 1)`.
pub const DEVICE_REG_FLAG_SET_TOPOLOGY: u32 = 1 << 0;
pub const DEVICE_REG_VALID_FLAGS: u32 = DEVICE_REG_FLAG_SET_TOPOLOGY;

/// `DEVICE_MSG_CLAIM` flag: attach explicit PCI BDF (`has_bdf = 1`, required).
pub const DEVICE_CLAIM_FLAG_HAS_BDF: u32 = 1 << 0;
pub const DEVICE_CLAIM_VALID_FLAGS: u32 = DEVICE_CLAIM_FLAG_HAS_BDF;

/// Lossless `DEVICE_MSG_QUERY` modes.
pub const DEVICE_QUERY_REGISTRY: u32 = 0;
pub const DEVICE_QUERY_IOMMU: u32 = 1;
pub const DEVICE_QUERY_POWER: u32 = 2;
pub const DEVICE_QUERY_STATS: u32 = 3;
pub const DEVICE_QUERY_PCI_META: u32 = 4;

/// Allowed termination signals for `DEVICE_MSG_RELEASE`.
pub const SIGNAL_SIGKILL: u32 = 9;
pub const SIGNAL_SIGTERM: u32 = 15;

static RUNTIME_PID: AtomicU32 = AtomicU32::new(0);

#[repr(C)]
#[derive(Clone, Copy)]
pub struct DeviceRequest {
    pub sender_pid: u32,
    pub msg_type: u32,
    pub payload: [u8; syscall::IPC_INLINE_PAYLOAD_SIZE],
}

impl DeviceRequest {
    pub const fn zeroed() -> Self {
        Self {
            sender_pid: 0,
            msg_type: 0,
            payload: [0; syscall::IPC_INLINE_PAYLOAD_SIZE],
        }
    }
}

const _: () = assert!(core::mem::size_of::<DeviceRequest>() == syscall::IPC_ENVELOPE_SIZE);
const _: () = assert!(core::mem::offset_of!(DeviceRequest, payload) == syscall::IPC_HEADER_SIZE);

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DeviceReply {
    pub status: i64,
    pub handle: u64,
    pub value0: u64,
    pub value1: u64,
    pub flags: u32,
    pub _pad: [u8; 28],
}

const _: () = assert!(core::mem::size_of::<DeviceReply>() == 64);

impl DeviceReply {
    pub const fn ok(handle: u64, value0: u64, value1: u64, flags: u32) -> Self {
        Self {
            status: 0,
            handle,
            value0,
            value1,
            flags,
            _pad: [0; 28],
        }
    }

    pub const fn error(status: i64) -> Self {
        Self {
            status,
            handle: 0,
            value0: 0,
            value1: 0,
            flags: 0,
            _pad: [0; 28],
        }
    }
}

/// Registers canonical endpoint `6` (`device_server`) with the kernel.
/// Returns `true` on success or `EEXIST`, `false` on fatal registration error.
pub fn register_endpoint() -> bool {
    let name = b"device_server";
    // SAFETY: `name` is a valid static byte slice and `SERVER_ENDPOINT_ID` is fixed.
    let rc = unsafe {
        syscall::syscall3(
            syscall::SYS_IPC_REGISTER,
            name.as_ptr() as u64,
            name.len() as u64,
            SERVER_ENDPOINT_ID,
        )
    };
    rc >= 0 || rc == syscall::EEXIST
}

/// Returns the cached runtime PID of `device_server`, querying `SYS_GETPID` once.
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

/// Receives the next IPC request, zeroing `request` before the syscall to prevent
/// stale trailing bytes from leaking across callers.
///
/// Returns `Ok(Some(payload_len))` on a valid message, `Ok(None)` on timeout,
/// or `Err(errno)` on malformed header length or IPC error.
pub fn recv_request(request: &mut DeviceRequest) -> Result<Option<usize>, i64> {
    *request = DeviceRequest::zeroed();
    // SAFETY: `request` is a valid mutable 200-byte ABI envelope for `SYS_IPC_RECV`.
    let rc = unsafe {
        syscall::syscall4(
            syscall::SYS_IPC_RECV,
            SERVER_ENDPOINT_ID,
            request as *mut DeviceRequest as u64,
            core::mem::size_of::<DeviceRequest>() as u64,
            syscall::IPC_FLAG_TIMEOUT | IPC_RECV_TIMEOUT_MS,
        )
    };

    if rc == syscall::ETIMEDOUT {
        return Ok(None);
    }
    if rc < 0 {
        return Err(rc);
    }
    let received = rc as usize;
    if received < syscall::IPC_HEADER_SIZE {
        return Err(syscall::EINVAL);
    }
    let payload_len = (received - syscall::IPC_HEADER_SIZE).min(syscall::IPC_INLINE_PAYLOAD_SIZE);
    Ok(Some(payload_len))
}

/// Sends a bounded non-deadlocking reply to `destination_pid` with bit 1 clear
/// (so `IPC_FLAG_INJECT_SRC_PID` never overwrites `DeviceReply.status`).
pub fn send_reply(destination_pid: u32, reply: &DeviceReply) -> i64 {
    if destination_pid == 0 {
        return syscall::EINVAL;
    }
    let flags = syscall::ipc_send_timeout_flags(IPC_REPLY_TIMEOUT_MS);
    // SAFETY: `reply` points to a valid 64-byte `DeviceReply` for the syscall duration.
    unsafe {
        syscall::syscall6(
            syscall::SYS_IPC_SEND,
            destination_pid as u64,
            reply as *const DeviceReply as u64,
            core::mem::size_of::<DeviceReply>() as u64,
            flags,
            0,
            0,
        )
    }
}

#[inline]
pub fn read_u32(payload: &[u8], offset: usize) -> Result<u32, i64> {
    let end = offset.checked_add(4).ok_or(syscall::EINVAL)?;
    let bytes = payload.get(offset..end).ok_or(syscall::EINVAL)?;
    Ok(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

#[inline]
pub fn read_u64(payload: &[u8], offset: usize) -> Result<u64, i64> {
    let end = offset.checked_add(8).ok_or(syscall::EINVAL)?;
    let bytes = payload.get(offset..end).ok_or(syscall::EINVAL)?;
    Ok(u64::from_le_bytes([
        bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
    ]))
}
