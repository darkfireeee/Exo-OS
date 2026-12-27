//! IPC control-plane wire protocol, bounded transport, and authorization policy
//! for `init_server` (PID 1, endpoint `1`).

use exo_syscall_abi as syscall;

pub const SERVER_ENDPOINT_ID: u64 = 1;
pub const IPC_RECV_TIMEOUT_MS: u64 = 200;
pub const IPC_REPLY_TIMEOUT_MS: u64 = 12;
pub const SERVICE_NAME_MAX: usize = 64;

pub const INIT_MSG_HEARTBEAT: u32 = 0;
pub const INIT_MSG_START: u32 = 1;
pub const INIT_MSG_STOP: u32 = 2;
pub const INIT_MSG_STATUS: u32 = 3;
pub const INIT_MSG_RESTART: u32 = 4;
pub const INIT_MSG_CHILD_DIED: u32 = 5;
pub const INIT_MSG_PREPARE_ISOLATION: u32 = 6;
pub const INIT_MSG_PREPARE_ISOLATION_ACK: u32 = 7;
/// ExoPhoenix Strate 2 asynchronous reconvergence trigger sent after Wave R2 (P2).
pub const INIT_MSG_RELAUNCH_STRATE2: u32 = 8;
/// ExoPhoenix destructive cold respawn trigger (`F3` / P6.3): SIGKILL + parallel R0->R1->R2 + PHX-03.
pub const INIT_MSG_COLD_RESPAWN_PHOENIX: u32 = 9;
/// Authorized system power request from Strate 2 desktop (`payload[0]`: 1 = Reboot, 2 = PowerOff).
pub const INIT_MSG_POWER_ACTION: u32 = 10;
/// Password of the administrator, then the new one: see `admin.rs`.
pub const INIT_MSG_ADMIN_SET: u32 = 11;
/// Password of the administrator, then one thing to do: see `console.rs`.
pub const INIT_MSG_ADMIN_RUN: u32 = 12;
/// A password alone, from the desktop: does it open the screen? It gives no right.
pub const INIT_MSG_UNLOCK: u32 = 13;

#[repr(C)]
pub struct InitRequest {
    pub sender_pid: u32,
    pub msg_type: u32,
    pub payload: [u8; syscall::IPC_INLINE_PAYLOAD_SIZE],
}

impl InitRequest {
    pub const fn zeroed() -> Self {
        Self {
            sender_pid: 0,
            msg_type: 0,
            payload: [0; syscall::IPC_INLINE_PAYLOAD_SIZE],
        }
    }
}

impl Default for InitRequest {
    fn default() -> Self {
        Self::zeroed()
    }
}

const _: () = assert!(core::mem::size_of::<InitRequest>() == syscall::IPC_ENVELOPE_SIZE);
const _: () = assert!(core::mem::offset_of!(InitRequest, payload) == syscall::IPC_HEADER_SIZE);

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InitReply {
    pub status: i64,
    pub data: [u8; 56],
}

const _: () = assert!(core::mem::size_of::<InitReply>() == 64);

impl InitReply {
    pub const fn ok() -> Self {
        Self {
            status: 0,
            data: [0; 56],
        }
    }

    pub const fn error(status: i64) -> Self {
        Self {
            status,
            data: [0; 56],
        }
    }
}

/// Authorizes an incoming control-plane IPC request based on kernel-attested caller
/// identity (`sender_pid`, `sender_class`) and Zero-Trust restriction bitmask.
///
/// Note: `sender_pid == 0` represents direct Ring 0 kernel notifications
/// (`INIT_MSG_RELAUNCH_STRATE2`, `INIT_MSG_COLD_RESPAWN_PHOENIX`) injected via
/// kernel `send_raw`; userspace callers always receive their real PID stamped by
/// `authorize_and_stamp_ipc_send`.
pub fn authorize_request(
    sender_pid: u32,
    sender_class: u8,
    sender_restrictions: u32,
    msg_type: u32,
) -> Result<(), i64> {
    if sender_pid > 1 {
        if (sender_restrictions & syscall::EXO_RESTRICT_SANDBOX_FULL) != 0 {
            return Err(syscall::EPERM);
        }
        if msg_type != INIT_MSG_HEARTBEAT
            && (sender_restrictions & syscall::EXO_RESTRICT_NO_RING1_CRITICAL_IPC) != 0
        {
            return Err(syscall::EPERM);
        }
    }

    let is_kernel_or_init = sender_pid == 0 || sender_pid == 1;
    let can_control_services = is_kernel_or_init
        || matches!(
            sender_class,
            syscall::SVC_INIT_SERVER | syscall::SVC_EXO_SHIELD
        );
    let can_power_action = is_kernel_or_init
        || matches!(
            sender_class,
            syscall::SVC_INIT_SERVER | syscall::SVC_EXO_COMPOSITOR | syscall::SVC_EXOSH
        );

    match msg_type {
        INIT_MSG_HEARTBEAT | INIT_MSG_STATUS => Ok(()),
        INIT_MSG_START
        | INIT_MSG_STOP
        | INIT_MSG_RESTART
        | INIT_MSG_PREPARE_ISOLATION
        | INIT_MSG_RELAUNCH_STRATE2 => {
            if can_control_services {
                Ok(())
            } else {
                Err(syscall::EPERM)
            }
        }
        INIT_MSG_CHILD_DIED | INIT_MSG_COLD_RESPAWN_PHOENIX => {
            if is_kernel_or_init {
                Ok(())
            } else {
                Err(syscall::EPERM)
            }
        }
        // Only the shell of the console: `init` has started it, and nobody else has its class.
        INIT_MSG_ADMIN_SET | INIT_MSG_ADMIN_RUN => {
            if sender_class == syscall::SVC_EXOSH && sender_restrictions == 0 {
                Ok(())
            } else {
                Err(syscall::EPERM)
            }
        }
        INIT_MSG_UNLOCK => {
            if sender_class == syscall::SVC_EXO_COMPOSITOR && sender_restrictions == 0 {
                Ok(())
            } else {
                Err(syscall::EPERM)
            }
        }
        INIT_MSG_POWER_ACTION => {
            if can_power_action {
                Ok(())
            } else {
                Err(syscall::EPERM)
            }
        }
        _ => Err(syscall::EINVAL),
    }
}

/// Registers `init_server` on canonical endpoint `1`.
pub fn register_endpoint() -> bool {
    let name = b"init_server";
    // SAFETY: `name` points to a valid static byte slice and canonical endpoint ID `1`.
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

/// Receives the next control-plane request, zeroing `request` first to eliminate
/// stale-payload bleed and returning `Ok(Some(payload_len))` for valid frames.
pub fn recv_request(request: &mut InitRequest) -> Result<Option<usize>, i64> {
    *request = InitRequest::zeroed();
    // SAFETY: `request` is a valid 200-byte mutable ABI struct writable by `SYS_IPC_RECV`.
    let rc = unsafe {
        syscall::syscall4(
            syscall::SYS_IPC_RECV,
            SERVER_ENDPOINT_ID,
            request as *mut InitRequest as u64,
            core::mem::size_of::<InitRequest>() as u64,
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

/// Sends an `InitReply` to `reply_ep` using a bounded timeout (`IPC_REPLY_TIMEOUT_MS`)
/// with bit 1 (`IPC_FLAG_INJECT_SRC_PID`) cleared so a stalled client can never deadlock
/// PID 1 and the kernel never overwrites `reply.status`.
pub fn send_reply_endpoint(reply_ep: u64, reply: &InitReply) -> i64 {
    if reply_ep == 0 {
        return syscall::EINVAL;
    }
    let flags = syscall::ipc_send_timeout_flags(IPC_REPLY_TIMEOUT_MS);
    // SAFETY: `reply` is a valid 64-byte `#[repr(C)]` struct readable for `size_of::<InitReply>()`.
    unsafe {
        syscall::syscall6(
            syscall::SYS_IPC_SEND,
            reply_ep,
            reply as *const InitReply as u64,
            core::mem::size_of::<InitReply>() as u64,
            flags,
            0,
            0,
        )
    }
}

pub fn send_reply(destination_pid: u32, reply: &InitReply) -> i64 {
    send_reply_endpoint(destination_pid as u64, reply)
}

#[inline]
pub fn read_service_name(payload: &[u8]) -> Option<&[u8]> {
    let len = payload.first().copied()? as usize;
    if len == 0 || len > SERVICE_NAME_MAX {
        return None;
    }
    let end = 1usize.checked_add(len)?;
    payload.get(1..end)
}

#[inline]
pub fn read_u32(payload: &[u8], offset: usize) -> Result<u32, i64> {
    let end = offset.checked_add(4).ok_or(syscall::EINVAL)?;
    let bytes = payload.get(offset..end).ok_or(syscall::EINVAL)?;
    Ok(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

#[inline]
pub fn read_i32(payload: &[u8], offset: usize) -> Result<i32, i64> {
    let end = offset.checked_add(4).ok_or(syscall::EINVAL)?;
    let bytes = payload.get(offset..end).ok_or(syscall::EINVAL)?;
    Ok(i32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

#[inline]
pub fn read_u64(payload: &[u8], offset: usize) -> Result<u64, i64> {
    let end = offset.checked_add(8).ok_or(syscall::EINVAL)?;
    let bytes = payload.get(offset..end).ok_or(syscall::EINVAL)?;
    Ok(u64::from_le_bytes([
        bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
    ]))
}

pub fn heartbeat_reply(pid: u32, running_count: u32, running_mask: u64) -> InitReply {
    let mut reply = InitReply::ok();
    reply.data[0..4].copy_from_slice(&pid.to_le_bytes());
    reply.data[4..8].copy_from_slice(&running_count.to_le_bytes());
    reply.data[8..16].copy_from_slice(&running_mask.to_le_bytes());
    reply
}

pub fn status_reply(
    index: u32,
    pid: u32,
    delay_ticks: u32,
    running: bool,
    critical: bool,
) -> InitReply {
    let mut reply = InitReply::ok();
    reply.data[0..4].copy_from_slice(&index.to_le_bytes());
    reply.data[4..8].copy_from_slice(&pid.to_le_bytes());
    reply.data[8..12].copy_from_slice(&delay_ticks.to_le_bytes());
    reply.data[12] = if running { 1 } else { 0 };
    reply.data[13] = if critical { 1 } else { 0 };
    reply
}

pub fn lifecycle_reply(pid: u32, running_mask: u64) -> InitReply {
    let mut reply = InitReply::ok();
    reply.data[0..4].copy_from_slice(&pid.to_le_bytes());
    reply.data[8..16].copy_from_slice(&running_mask.to_le_bytes());
    reply
}

pub fn isolation_reply(
    checkpoint_tag: &[u8; 32],
    running_count: u32,
    running_mask: u64,
) -> InitReply {
    let mut reply = InitReply::ok();
    reply.data[0..32].copy_from_slice(checkpoint_tag);
    reply.data[32..36].copy_from_slice(&running_count.to_le_bytes());
    reply.data[36..44].copy_from_slice(&running_mask.to_le_bytes());
    reply.data[44..48].copy_from_slice(&INIT_MSG_PREPARE_ISOLATION_ACK.to_le_bytes());
    reply
}
