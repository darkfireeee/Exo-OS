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

/// Receives one request into `request`, zeroing stale bytes before `SYS_IPC_RECV`
/// and returning `Ok(Some(received_bytes))` bounded to `AUDIO_REQ_SIZE`.
pub fn recv_request(request: &mut syscall::AudioRequest) -> Result<Option<usize>, i64> {
    *request = syscall::AudioRequest::default();
    // SAFETY: `request` is a valid mutable stack `AudioRequest` bounded to `AUDIO_REQ_SIZE`.
    let rc = unsafe {
        syscall::syscall4(
            syscall::SYS_IPC_RECV,
            SERVER_ENDPOINT_ID,
            request as *mut syscall::AudioRequest as u64,
            AUDIO_REQ_SIZE as u64,
            syscall::IPC_FLAG_TIMEOUT | (IPC_RECV_TIMEOUT_MS & !1),
        )
    };
    if rc == syscall::ETIMEDOUT {
        return Ok(None);
    }
    if rc < 0 {
        return Err(rc);
    }
    Ok(Some((rc as usize).min(AUDIO_REQ_SIZE)))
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
