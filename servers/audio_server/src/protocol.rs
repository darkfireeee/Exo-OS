use core::sync::atomic::{AtomicU32, Ordering};
use exo_syscall_abi as syscall;

pub const SERVER_ENDPOINT_ID: u64 = syscall::AUDIO_SERVER_ENDPOINT;
pub const IPC_RECV_TIMEOUT_MS: u64 = 5_000;
pub const IPC_REPLY_TIMEOUT_MS: u64 = 12;

/// Non-breaking extensions above canonical `AUDIO_MSG_*` (`0..=2` in `libs/exo-wire/src/audio.rs`).
pub const AUDIO_MSG_HEARTBEAT: u32 = 3;
pub const AUDIO_MSG_STATS: u32 = 4;

pub const AUDIO_REQ_SIZE: usize = core::mem::size_of::<syscall::AudioRequest>();
pub const AUDIO_REQ_MIN_HEADER_SIZE: usize = 16; // sender_pid(4) + msg_type(4) + reply_endpoint(8)
pub const AUDIO_REQ_ONE_ARG_SIZE: usize = 20; // + a(4)
pub const AUDIO_REQ_TWO_ARG_SIZE: usize = 24; // + b(4)

pub const MIN_BEEP_FREQ_HZ: u32 = 100;
pub const MAX_BEEP_FREQ_HZ: u32 = 10_000;
pub const MIN_BEEP_DUR_MS: u32 = 10;
/// Bounded to 740 ms so synthesized 44.1 kHz stereo PCM always fits inside `PCM_BUFFER_LEN`
/// (65536 `i16` samples = 128 KiB HDA DMA buffer) without silent tail truncation.
pub const MAX_BEEP_DUR_MS: u32 = 740;

const _: () = assert!(core::mem::size_of::<syscall::AudioRequest>() == 40);
const _: () = assert!(core::mem::size_of::<syscall::AudioReply>() == 24);
const _: () = assert!(AUDIO_REQ_SIZE <= syscall::IPC_KERNEL_MAX_MSG_SIZE);

static CACHED_SELF_PID: AtomicU32 = AtomicU32::new(0);

/// Returns `true` iff `reply_endpoint` is valid for `sender_pid` (prevents cross-PID
/// reflector / reply-injection attacks).
#[inline]
pub const fn validate_reply_endpoint(sender_pid: u32, reply_endpoint: u64) -> bool {
    if reply_endpoint == 0 {
        return true;
    }
    if sender_pid == 0 {
        return false;
    }
    if (reply_endpoint & (1u64 << 63)) != 0 {
        return false;
    }
    let hi = (reply_endpoint >> 32) as u32;
    if hi != 0 {
        hi == sender_pid
    } else {
        reply_endpoint == sender_pid as u64
    }
}

#[inline]
pub const fn reply_error(status: i64) -> syscall::AudioReply {
    syscall::AudioReply {
        status,
        _reserved: [0; 16],
    }
}

#[inline]
pub const fn reply_ok() -> syscall::AudioReply {
    syscall::AudioReply {
        status: 0,
        _reserved: [0; 16],
    }
}

/// Safely decodes a raw IPC message (`<= IPC_KERNEL_MAX_MSG_SIZE`) into an `AudioRequest`
/// plus effective decoded byte length (`16..=40`), with zero unaligned pointer casts.
///
/// Receiving into a full `IPC_KERNEL_MAX_MSG_SIZE` (`240`-byte) buffer prevents Ring 0's
/// non-truncating `InnerRing::dequeue()` from wedging the mailbox head with `EMSGSIZE`
/// whenever a caller sends a 200-byte capability-token envelope or oversized probe.
pub fn decode_audio_request(raw: &[u8]) -> Result<(syscall::AudioRequest, usize), i64> {
    if raw.len() < AUDIO_REQ_MIN_HEADER_SIZE {
        return Err(syscall::EINVAL);
    }
    let mut req = syscall::AudioRequest::default();
    req.sender_pid = u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]);
    req.msg_type = u32::from_le_bytes([raw[4], raw[5], raw[6], raw[7]]);
    req.reply_endpoint = u64::from_le_bytes([
        raw[8], raw[9], raw[10], raw[11], raw[12], raw[13], raw[14], raw[15],
    ]);
    if raw.len() >= AUDIO_REQ_ONE_ARG_SIZE {
        req.a = u32::from_le_bytes([raw[16], raw[17], raw[18], raw[19]]);
    }
    if raw.len() >= AUDIO_REQ_TWO_ARG_SIZE {
        req.b = u32::from_le_bytes([raw[20], raw[21], raw[22], raw[23]]);
    }
    if raw.len() > AUDIO_REQ_TWO_ARG_SIZE {
        let extra = (raw.len() - AUDIO_REQ_TWO_ARG_SIZE).min(req._reserved.len());
        req._reserved[..extra].copy_from_slice(&raw[AUDIO_REQ_TWO_ARG_SIZE..AUDIO_REQ_TWO_ARG_SIZE + extra]);
    }
    Ok((req, raw.len().min(AUDIO_REQ_SIZE)))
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

/// Registers canonical endpoint `16` (`audio_server`) with the kernel/broker.
pub fn register_endpoint() -> bool {
    syscall::register_endpoint(b"audio_server", SERVER_ENDPOINT_ID)
}

/// Receives one raw message into a full `IPC_KERNEL_MAX_MSG_SIZE` (`240`-byte) buffer,
/// scrubbing stale bytes before `SYS_IPC_RECV` so Ring 0 `InnerRing::dequeue()` can never
/// stall the queue head with `EMSGSIZE`.
pub fn recv_raw_message(buf: &mut [u8; syscall::IPC_KERNEL_MAX_MSG_SIZE]) -> Result<Option<usize>, i64> {
    buf.fill(0);
    // SAFETY: `buf` is a valid mutable 240-byte stack buffer matching `IPC_KERNEL_MAX_MSG_SIZE`.
    let rc = unsafe {
        syscall::syscall4(
            syscall::SYS_IPC_RECV,
            SERVER_ENDPOINT_ID,
            buf.as_mut_ptr() as u64,
            buf.len() as u64,
            syscall::IPC_FLAG_TIMEOUT | (IPC_RECV_TIMEOUT_MS & !1),
        )
    };
    if rc == syscall::ETIMEDOUT {
        return Ok(None);
    }
    if rc < 0 {
        return Err(rc);
    }
    Ok(Some((rc as usize).min(buf.len())))
}

/// Sends an `AudioReply` with a bit-1-safe bounded timeout so a dead or stalled peer
/// can never wedge `audio_server`.
pub fn send_reply(reply_target: u64, reply: &syscall::AudioReply) -> i64 {
    if reply_target == 0 {
        return 0;
    }
    let flags = syscall::ipc_send_timeout_flags(IPC_REPLY_TIMEOUT_MS);
    // SAFETY: `reply` is a valid `#[repr(C)] AudioReply` alive for the duration of `SYS_IPC_SEND`.
    unsafe {
        syscall::syscall6(
            syscall::SYS_IPC_SEND,
            reply_target,
            reply as *const syscall::AudioReply as u64,
            core::mem::size_of::<syscall::AudioReply>() as u64,
            flags,
            0,
            0,
        )
    }
}
