use core::sync::atomic::{AtomicU32, Ordering};
use exo_syscall_abi as syscall;

pub const SERVER_ENDPOINT_ID: u64 = 8;
pub const IPC_RECV_TIMEOUT_MS: u64 = 5_000;
pub const IPC_REPLY_TIMEOUT_MS: u64 = 12;

pub const SCHED_MSG_HEARTBEAT: u32 = 0;
pub const SCHED_MSG_THREAD_REGISTER: u32 = 1;
pub const SCHED_MSG_SET_PRIORITY: u32 = 2;
pub const SCHED_MSG_SET_POLICY: u32 = 3;
pub const SCHED_MSG_SET_AFFINITY: u32 = 4;
pub const SCHED_MSG_YIELD: u32 = 5;
pub const SCHED_MSG_GET_STAT: u32 = 6;
pub const SCHED_MSG_REALTIME_ADMIT: u32 = 7;
pub const SCHED_MSG_REALTIME_RELEASE: u32 = 8;
pub const SCHED_MSG_THREAD_UNREGISTER: u32 = 9;
pub const SCHED_MSG_STATS: u32 = 10;

static CACHED_SELF_PID: AtomicU32 = AtomicU32::new(0);

#[repr(C)]
#[derive(Clone, Copy)]
pub struct SchedulerRequest {
    pub sender_pid: u32,
    pub msg_type: u32,
    pub payload: [u8; syscall::IPC_INLINE_PAYLOAD_SIZE],
}

impl SchedulerRequest {
    pub const fn zeroed() -> Self {
        Self {
            sender_pid: 0,
            msg_type: 0,
            payload: [0; syscall::IPC_INLINE_PAYLOAD_SIZE],
        }
    }
}

const _: () = assert!(core::mem::size_of::<SchedulerRequest>() == syscall::IPC_ENVELOPE_SIZE);
const _: () = assert!(core::mem::offset_of!(SchedulerRequest, payload) == syscall::IPC_HEADER_SIZE);

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SchedulerReply {
    pub status: i64,
    pub handle: u64,
    pub value0: u64,
    pub value1: u64,
    pub flags: u32,
    pub _pad: [u8; 28],
}

const _: () = assert!(core::mem::size_of::<SchedulerReply>() == 64);

impl SchedulerReply {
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

/// Returns this server's runtime PID, cached after the first successful `SYS_GETPID`.
#[inline]
pub fn current_pid() -> u32 {
    let cached = CACHED_SELF_PID.load(Ordering::Relaxed);
    if cached != 0 {
        return cached;
    }
    #[cfg(target_os = "none")]
    {
        // SAFETY: `SYS_GETPID` takes no pointer arguments and has no side effects.
        let pid = unsafe { syscall::syscall0(syscall::SYS_GETPID) };
        if pid > 0 && pid <= u32::MAX as i64 {
            let pid_u32 = pid as u32;
            CACHED_SELF_PID.store(pid_u32, Ordering::Relaxed);
            return pid_u32;
        }
    }
    0
}

/// Registers canonical endpoint `8` (`scheduler_server`) with the kernel/broker.
pub fn register_endpoint() -> bool {
    syscall::register_endpoint(b"scheduler_server", SERVER_ENDPOINT_ID)
}

/// Receives one request into `request`, scrubbing stale bytes before the syscall
/// and returning `Ok(Some(payload_len))` bounded to kernel-reported bytes.
pub fn recv_request(request: &mut SchedulerRequest) -> Result<Option<usize>, i64> {
    *request = SchedulerRequest::zeroed();
    // SAFETY: the kernel writes into `request`, bounded to `size_of::<SchedulerRequest>()`.
    let rc = unsafe {
        syscall::syscall4(
            syscall::SYS_IPC_RECV,
            SERVER_ENDPOINT_ID,
            request as *mut SchedulerRequest as u64,
            core::mem::size_of::<SchedulerRequest>() as u64,
            syscall::IPC_FLAG_TIMEOUT | (IPC_RECV_TIMEOUT_MS & !1),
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

/// Sends a reply with a bit-1-safe bounded timeout so a dead or stalled peer
/// can never wedge `scheduler_server`.
pub fn send_reply(destination_pid: u32, reply: &SchedulerReply) -> i64 {
    if destination_pid == 0 {
        return 0;
    }
    let flags = syscall::ipc_send_timeout_flags(IPC_REPLY_TIMEOUT_MS);
    // SAFETY: `reply` is a valid `#[repr(C)] SchedulerReply` alive for the duration of `SYS_IPC_SEND`.
    unsafe {
        syscall::syscall6(
            syscall::SYS_IPC_SEND,
            destination_pid as u64,
            reply as *const SchedulerReply as u64,
            core::mem::size_of::<SchedulerReply>() as u64,
            flags,
            0,
            0,
        )
    }
}

#[inline]
pub fn read_i32(payload: &[u8], offset: usize) -> Result<i32, i64> {
    let end = offset.checked_add(4).ok_or(syscall::EINVAL)?;
    let bytes = payload.get(offset..end).ok_or(syscall::EINVAL)?;
    Ok(i32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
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
