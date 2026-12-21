use exo_syscall_abi as syscall;

pub const SERVER_ENDPOINT_ID: u64 = 5;
pub const IPC_RECV_TIMEOUT_MS: u64 = 5_000;
pub const IPC_REPLY_TIMEOUT_MS: u64 = 12;

pub const MEMORY_MSG_HEARTBEAT: u32 = 0;
pub const MEMORY_MSG_ALLOC: u32 = 1;
pub const MEMORY_MSG_FREE: u32 = 2;
pub const MEMORY_MSG_PROTECT: u32 = 3;
pub const MEMORY_MSG_QUERY: u32 = 4;
pub const MEMORY_MSG_SHM_CREATE: u32 = 5;
pub const MEMORY_MSG_SHM_ATTACH: u32 = 6;
pub const MEMORY_MSG_SHM_DESTROY: u32 = 7;
pub const MEMORY_MSG_QUOTA_SET: u32 = 8;
pub const MEMORY_MSG_QUOTA_QUERY: u32 = 9;
/// Reap all regions, SHM attachments, and idle quota entry owned by an exited PID
/// (`init_server` or kernel-attested `exo_shield` only).
pub const MEMORY_MSG_CLEANUP_PID: u32 = 10;
/// Query live service telemetry (`init_server`, `exo_shield`, `exosh`, `exo_compositor`).
pub const MEMORY_MSG_STATS: u32 = 11;

#[repr(C)]
pub struct MemoryRequest {
    pub sender_pid: u32,
    pub msg_type: u32,
    pub payload: [u8; syscall::IPC_INLINE_PAYLOAD_SIZE],
}

impl MemoryRequest {
    pub const fn zeroed() -> Self {
        Self {
            sender_pid: 0,
            msg_type: 0,
            payload: [0; syscall::IPC_INLINE_PAYLOAD_SIZE],
        }
    }
}

impl Default for MemoryRequest {
    fn default() -> Self {
        Self::zeroed()
    }
}

const _: () = assert!(core::mem::size_of::<MemoryRequest>() == syscall::IPC_ENVELOPE_SIZE);
const _: () = assert!(core::mem::offset_of!(MemoryRequest, payload) == syscall::IPC_HEADER_SIZE);

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MemoryReply {
    pub status: i64,
    pub handle: u64,
    pub value0: u64,
    pub value1: u64,
    pub flags: u64,
    pub _pad: [u8; 24],
}

const _: () = assert!(core::mem::size_of::<MemoryReply>() == 64);

impl MemoryReply {
    pub const fn ok(handle: u64, value0: u64, value1: u64, flags: u64) -> Self {
        Self {
            status: 0,
            handle,
            value0,
            value1,
            flags,
            _pad: [0; 24],
        }
    }

    pub const fn error(status: i64) -> Self {
        Self {
            status,
            handle: 0,
            value0: 0,
            value1: 0,
            flags: 0,
            _pad: [0; 24],
        }
    }
}

/// Registers `memory_server` on canonical endpoint `5` and reports whether registration succeeded.
pub fn register_endpoint() -> bool {
    let name = b"memory_server";
    // SAFETY: `name` points to a valid static byte slice and fixed Stratum 1 endpoint ID `5`.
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

/// Receives the next IPC request, zeroing `request` first so stale bytes from prior
/// callers can never bleed into shorter messages.
///
/// Returns `Ok(Some(payload_len))` on a valid message, `Ok(None)` on `ETIMEDOUT` or a
/// truncated frame shorter than `IPC_HEADER_SIZE`, or `Err(errno)` on syscall error.
pub fn recv_request(request: &mut MemoryRequest) -> Result<Option<usize>, i64> {
    *request = MemoryRequest::zeroed();
    // SAFETY: `request` is a valid mutable 200-byte ABI struct writable by the kernel.
    let rc = unsafe {
        syscall::syscall4(
            syscall::SYS_IPC_RECV,
            SERVER_ENDPOINT_ID,
            request as *mut MemoryRequest as u64,
            core::mem::size_of::<MemoryRequest>() as u64,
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
        return Ok(None);
    }
    let payload_len = received
        .saturating_sub(syscall::IPC_HEADER_SIZE)
        .min(syscall::IPC_INLINE_PAYLOAD_SIZE);
    Ok(Some(payload_len))
}

/// Sends a reply with a bounded timeout (`IPC_REPLY_TIMEOUT_MS`) and bit 1
/// (`IPC_FLAG_INJECT_SRC_PID`) cleared so a stuck client cannot deadlock `memory_server`
/// and the kernel never overwrites `reply.status`.
pub fn send_reply(destination_pid: u32, reply: &MemoryReply) -> i64 {
    if destination_pid == 0 {
        return syscall::EINVAL;
    }
    let flags = syscall::ipc_send_timeout_flags(IPC_REPLY_TIMEOUT_MS);
    // SAFETY: `reply` is a valid 64-byte `#[repr(C)]` struct readable for `size_of::<MemoryReply>()`.
    unsafe {
        syscall::syscall6(
            syscall::SYS_IPC_SEND,
            destination_pid as u64,
            reply as *const MemoryReply as u64,
            core::mem::size_of::<MemoryReply>() as u64,
            flags,
            0,
            0,
        )
    }
}

/// Queries this server's own PID from the kernel.
pub fn current_pid() -> u32 {
    // SAFETY: `SYS_GETPID` takes no pointer arguments and cannot fault.
    let pid = unsafe { syscall::syscall0(syscall::SYS_GETPID) };
    if pid > 0 {
        pid as u32
    } else {
        0
    }
}

/// Reads boot-time entropy to randomize opaque region handles across reboots.
pub fn seed_handle_entropy() -> u64 {
    #[cfg(target_os = "none")]
    {
        let mut buf = [0u8; 8];
        // SAFETY: `buf` is a valid 8-byte stack buffer writable by `SYS_GETRANDOM`.
        let rc = unsafe {
            syscall::syscall3(
                syscall::SYS_GETRANDOM,
                buf.as_mut_ptr() as u64,
                buf.len() as u64,
                0,
            )
        };
        if rc == 8 {
            return u64::from_le_bytes(buf);
        }
        #[repr(C)]
        struct Timespec {
            tv_sec: i64,
            tv_nsec: i64,
        }
        let mut ts = Timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: `ts` is a valid stack `Timespec` writable by `SYS_CLOCK_GETTIME`.
        let _ = unsafe {
            syscall::syscall2(
                syscall::SYS_CLOCK_GETTIME,
                1,
                &mut ts as *mut Timespec as u64,
            )
        };
        (ts.tv_sec as u64).rotate_left(32) ^ (ts.tv_nsec as u64)
    }
    #[cfg(not(target_os = "none"))]
    {
        0
    }
}

#[inline]
pub fn payload_u32(payload: &[u8], offset: usize) -> Result<u32, i64> {
    let end = offset.checked_add(4).ok_or(syscall::EINVAL)?;
    let bytes = payload.get(offset..end).ok_or(syscall::EINVAL)?;
    Ok(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

#[inline]
pub fn payload_u64(payload: &[u8], offset: usize) -> Result<u64, i64> {
    let end = offset.checked_add(8).ok_or(syscall::EINVAL)?;
    let bytes = payload.get(offset..end).ok_or(syscall::EINVAL)?;
    Ok(u64::from_le_bytes([
        bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
    ]))
}
