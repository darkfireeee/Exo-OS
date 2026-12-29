// ipc/rpc/raw.rs — call_raw: synchronous RPC call from syscall layer
//
// `call_raw` encapsulates a synchronous request/response exchange using
// two raw mailboxes (server + ephemeral responder).
//
// Protocol:
//   1. Allocates an ephemeral reply EndpointId (unique cookie).
//   2. Prefixes message with a `RawCallHeader` header containing this cookie.
//   3. Sends to server mailbox (`server_ep`).
//   4. Awaits return message on the ephemeral mailbox.
//   5. Releases ephemeral mailbox and returns reply payload.
//
// This approach is synchronous and no-alloc. Waiting yields back to the
// scheduler so userspace server can process the request.
//
// RULE IPC-CALL-01: call_raw is ALWAYS synchronous (no callbacks).
// RULE IPC-CALL-02: ephemeral mailboxes are released after each call.

use core::sync::atomic::{AtomicU64, Ordering};

use crate::ipc::channel::raw as channel_raw;
use crate::ipc::core::constants::MAX_MSG_SIZE;
use crate::ipc::core::types::{EndpointId, IpcError};
use crate::ipc::stats::counters::{StatEvent, IPC_STATS};
use crate::process::core::pid::Pid;
use crate::scheduler::sync::spinlock::SpinLock;
use crate::security::{service_class_of, ServiceClass};

const RAW_NOWAIT: u32 = 0x0001;
const CALL_TIMEOUT_NS: u64 = 300_000_000_000;

// ─────────────────────────────────────────────────────────────────────────────
// Cookie generator & single-use ephemeral reply capabilities (FIX-02)
// ─────────────────────────────────────────────────────────────────────────────

static CALL_COOKIE: AtomicU64 = AtomicU64::new(1);

#[inline]
fn splitmix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ (x >> 31)
}

#[inline]
fn next_cookie() -> u64 {
    let seq = CALL_COOKIE.fetch_add(1, Ordering::Relaxed);
    let now = monotonic_ns();
    let mixed = splitmix64(seq.wrapping_mul(0xD1B5_4A32_D192_ED03) ^ now);
    // Keep 63-bit non-zero unpredictable cookie (bit 63 is set by ephemeral_ep).
    (mixed & 0x7FFF_FFFF_FFFF_FFFF) | 1
}

const MAX_EPHEMERAL_REPLY_CAPS: usize = 64;

#[derive(Clone, Copy)]
struct EphemeralReplyCap {
    reply_ep: u64,
    caller_pid: u32,
    server_pid: u32,
}

impl EphemeralReplyCap {
    const EMPTY: Self = Self {
        reply_ep: 0,
        caller_pid: 0,
        server_pid: 0,
    };
}

static EPHEMERAL_REPLY_CAPS: SpinLock<[EphemeralReplyCap; MAX_EPHEMERAL_REPLY_CAPS]> =
    SpinLock::new([EphemeralReplyCap::EMPTY; MAX_EPHEMERAL_REPLY_CAPS]);

/// Registers an active single-use reply capability for `reply_ep` bound to
/// `(caller_pid, server_pid)`. Returns `false` if the table is full.
pub fn register_ephemeral_reply_cap(reply_ep: u64, caller_pid: u32, server_pid: u32) -> bool {
    if (reply_ep & (1u64 << 63)) == 0 {
        return false;
    }
    let mut table = EPHEMERAL_REPLY_CAPS.lock();
    for slot in table.iter_mut() {
        if slot.reply_ep == 0 {
            *slot = EphemeralReplyCap {
                reply_ep,
                caller_pid,
                server_pid,
            };
            return true;
        }
    }
    false
}

/// Removes an active ephemeral reply capability (idempotent).
pub fn unregister_ephemeral_reply_cap(reply_ep: u64) {
    if reply_ep == 0 {
        return;
    }
    let mut table = EPHEMERAL_REPLY_CAPS.lock();
    for slot in table.iter_mut() {
        if slot.reply_ep == reply_ep {
            *slot = EphemeralReplyCap::EMPTY;
            return;
        }
    }
}

/// Checks whether `sender_pid` holds an active reply capability for `reply_ep`.
pub fn is_ephemeral_reply_authorized(reply_ep: u64, sender_pid: u32) -> bool {
    if (reply_ep & (1u64 << 63)) == 0 || sender_pid == 0 {
        return false;
    }
    let table = EPHEMERAL_REPLY_CAPS.lock();
    for slot in table.iter() {
        if slot.reply_ep == reply_ep {
            // `server_pid == 0` is only used by kernel-internal / test callers without PID binding.
            return slot.server_pid == 0 || slot.server_pid == sender_pid;
        }
    }
    false
}

/// Atomically consumes the single-use reply capability for `reply_ep` if owned by `sender_pid`.
pub fn consume_ephemeral_reply_cap(reply_ep: u64, sender_pid: u32) -> bool {
    if (reply_ep & (1u64 << 63)) == 0 || sender_pid == 0 {
        return false;
    }
    let mut table = EPHEMERAL_REPLY_CAPS.lock();
    for slot in table.iter_mut() {
        if slot.reply_ep == reply_ep {
            if slot.server_pid == 0 || slot.server_pid == sender_pid {
                let _ = slot.caller_pid;
                *slot = EphemeralReplyCap::EMPTY;
                return true;
            }
            return false;
        }
    }
    false
}

// ─────────────────────────────────────────────────────────────────────────────
// RawCallHeader — header prefixed to each call_raw message
// ─────────────────────────────────────────────────────────────────────────────

/// Magic to validate header.
pub const CALL_MAGIC: u32 = 0x4558_4F43; // "EXOC"

/// Header prefixed to raw call payload.
#[repr(C)]
#[derive(Copy, Clone)]
struct RawCallHeader {
    /// Validation magic.
    magic: u32,
    /// Length of trailing payload (without this header).
    payload_len: u32,
    /// Correlation cookie (unique per call).
    cookie: u64,
    /// Ephemeral reply endpoint.
    reply_ep: u64,
}

const CALL_HEADER_SIZE: usize = core::mem::size_of::<RawCallHeader>();
pub const MAX_CALL_PAYLOAD: usize = MAX_MSG_SIZE - CALL_HEADER_SIZE;

// ─────────────────────────────────────────────────────────────────────────────
// Ephemeral EndpointId — based on cookie for uniqueness
// ─────────────────────────────────────────────────────────────────────────────

/// Constructs an ephemeral EndpointId from a cookie.
/// Uses private namespace (bit 63 = 1) to avoid collisions
/// with user endpoints.
fn ephemeral_ep(cookie: u64) -> Option<EndpointId> {
    // Bit 63 = 1 -> namespace "kernel ephemeral reply"
    let id = (1u64 << 63) | (cookie & 0x7FFF_FFFF_FFFF_FFFF);
    EndpointId::new(id)
}

#[cfg(not(test))]
#[inline]
fn monotonic_ns() -> u64 {
    crate::scheduler::timer::clock::monotonic_ns()
}

#[cfg(test)]
#[inline]
fn monotonic_ns() -> u64 {
    use std::sync::OnceLock;
    use std::time::Instant;

    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_nanos() as u64
}

#[cfg(not(test))]
#[inline]
fn yield_to_peer() {
    crate::arch::x86_64::smp::kernel_lock::be_alone();
    // SAFETY: no lock is held here.
    let has_switched = unsafe { crate::scheduler::core::switch::cooperative_reschedule() };
    if !has_switched {
        // Nobody else is ready here: to ask again and again would only stop the clock of this processor.
        crate::scheduler::timer::sleep_ns(100_000);
    }
}

#[cfg(test)]
#[inline]
fn yield_to_peer() {
    std::thread::yield_now();
}

#[cfg(test)]
static CALLER_IS_ENDING: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// What a server has to answer to somebody who is being killed. It may still be working on the request, with the
/// memory that goes with it, so the caller does not leave at once.
#[cfg(not(test))]
const KILLED_GRACE_NS: u64 = 5_000_000_000;
#[cfg(test)]
const KILLED_GRACE_NS: u64 = 10_000_000;

#[cfg(not(test))]
fn caller_is_ending() -> bool {
    let pid = Pid(crate::syscall::fast_path::syscall_current_pid());
    crate::process::core::registry::PROCESS_REGISTRY
        .find_by_pid(pid)
        .is_some_and(|pcb| crate::process::signal::delivery::is_ending(&pcb))
}

#[cfg(test)]
fn caller_is_ending() -> bool {
    CALLER_IS_ENDING.load(Ordering::Acquire)
}

/// A server that has ended does not answer any more. One that starts again in its place has not got
/// the request.
fn server_has_ended(server_pid: u32) -> bool {
    server_pid != 0 && !crate::process::is_alive(server_pid)
}

fn send_request(
    server_ep: EndpointId,
    server_pid: u32,
    data: &[u8],
    deadline_ns: u64,
) -> Result<(), IpcError> {
    let is_server = service_class_of(Pid(server_pid)) != ServiceClass::Unknown;
    let flags = match is_server && crate::process::has_one_thread(server_pid) {
        true => RAW_NOWAIT | channel_raw::SENDER_SLEEPS,
        false => RAW_NOWAIT,
    };
    loop {
        if server_has_ended(server_pid) {
            return Err(IpcError::Closed);
        }
        match channel_raw::send_raw(server_ep, data, flags) {
            Ok(_) => return Ok(()),
            Err(IpcError::WouldBlock) | Err(IpcError::QueueFull) => {
                if monotonic_ns() >= deadline_ns {
                    return Err(IpcError::Timeout);
                }
                yield_to_peer();
            }
            Err(err) => return Err(err),
        }
    }
}

fn recv_reply(
    reply_ep: EndpointId,
    server_pid: u32,
    raw_reply: &mut [u8; MAX_MSG_SIZE],
    mut deadline_ns: u64,
) -> Result<usize, IpcError> {
    let mut is_killed = false;
    #[cfg(not(test))]
    let current_tcb = crate::scheduler::core::switch::current_thread_raw();
    #[cfg(test)]
    let current_tcb = core::ptr::null_mut();

    loop {
        match channel_raw::recv_raw_or_register_waiter(reply_ep, raw_reply, current_tcb) {
            Ok(Some(n)) => return Ok(n),
            Ok(None) => {
                let now = monotonic_ns();
                let ended = server_has_ended(server_pid);
                if !is_killed && caller_is_ending() {
                    is_killed = true;
                    deadline_ns = deadline_ns.min(now.saturating_add(KILLED_GRACE_NS));
                }
                if ended || now >= deadline_ns {
                    channel_raw::clear_waiter(reply_ep, current_tcb);
                    // It may have answered just before its end.
                    return match channel_raw::recv_raw(reply_ep, raw_reply, RAW_NOWAIT) {
                        Ok(n) => Ok(n),
                        Err(_) if ended => Err(IpcError::Closed),
                        Err(_) if is_killed => Err(IpcError::Interrupted),
                        Err(_) => Err(IpcError::Timeout),
                    };
                }
                #[cfg(not(test))]
                unsafe {
                    let nap_ns = deadline_ns.saturating_sub(now).min(20_000_000);
                    crate::arch::x86_64::smp::kernel_lock::be_alone();
                    // The answer may have come since.
                    let is_still_awaited = || channel_raw::has_registered_waiter(reply_ep, current_tcb);
                    if !crate::scheduler::timer::sleep_ns_if(nap_ns, is_still_awaited) {
                        let _ = crate::scheduler::core::switch::cooperative_reschedule();
                    }
                    channel_raw::clear_waiter(reply_ep, current_tcb);
                }
                #[cfg(test)]
                {
                    std::thread::yield_now();
                    channel_raw::clear_waiter(reply_ep, current_tcb);
                }
            }
            Err(err) => {
                channel_raw::clear_waiter(reply_ep, current_tcb);
                return Err(err);
            }
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// call_raw
// ─────────────────────────────────────────────────────────────────────────────

/// Synchronous RPC call to `server_ep`.
///
/// - `msg`      : request payload (<= `MAX_CALL_PAYLOAD` bytes)
/// - `reply_buf`: buffer for reply payload
///
/// Returns number of reply bytes, or an `IpcError`.
///
/// # Errors
/// - `MessageTooLarge`  : `msg.len()` > MAX_CALL_PAYLOAD
/// - `OutOfResources`   : unable to allocate an ephemeral mailbox
/// - `NotFound`         : server not found (mailbox not open)
/// - `Timeout`          : server did not reply within deadline
#[cfg(test)]
pub fn call_raw(
    server_ep: EndpointId,
    msg: &[u8],
    reply_buf: &mut [u8],
) -> Result<usize, IpcError> {
    call_raw_for_pids(server_ep, 0, 0, msg, reply_buf)
}

/// Synchronous RPC call bound to `(caller_pid, server_pid)` for single-use
/// ephemeral reply capability enforcement (FIX-02). `Closed` as soon as `server_pid` ends.
pub fn call_raw_for_pids(
    server_ep: EndpointId,
    caller_pid: u32,
    server_pid: u32,
    msg: &[u8],
    reply_buf: &mut [u8],
) -> Result<usize, IpcError> {
    call_raw_with_timeout(server_ep, caller_pid, server_pid, msg, reply_buf, CALL_TIMEOUT_NS)
}

/// [`call_raw_for_pids`] with a caller-chosen reply deadline (`timeout_ns` from now)
/// instead of the 300 s default, for calls a user is waiting on.
pub fn call_raw_with_timeout(
    server_ep: EndpointId,
    caller_pid: u32,
    server_pid: u32,
    msg: &[u8],
    reply_buf: &mut [u8],
    timeout_ns: u64,
) -> Result<usize, IpcError> {
    if msg.len() > MAX_CALL_PAYLOAD {
        return Err(IpcError::MessageTooLarge);
    }

    IPC_STATS.record(StatEvent::RpcCall);

    // 1. Allocate unpredictable cookie and ephemeral reply endpoint.
    let cookie = next_cookie();
    let reply_ep = ephemeral_ep(cookie).ok_or(IpcError::InternalError)?;

    if !channel_raw::mailbox_open(reply_ep) {
        return Err(IpcError::OutOfResources);
    }
    if !register_ephemeral_reply_cap(reply_ep.get(), caller_pid, server_pid) {
        channel_raw::mailbox_close(reply_ep);
        return Err(IpcError::OutOfResources);
    }

    // 2. Build message: header + payload.
    let header = RawCallHeader {
        magic: CALL_MAGIC,
        payload_len: msg.len() as u32,
        cookie,
        reply_ep: reply_ep.get(),
    };

    let mut call_buf = [0u8; MAX_MSG_SIZE];
    // Serialize header (native little-endian, repr(C)).
    // SAFETY: RawCallHeader is repr(C) and call_buf is large enough.
    unsafe {
        core::ptr::write_unaligned(call_buf.as_mut_ptr() as *mut RawCallHeader, header);
    }
    call_buf[CALL_HEADER_SIZE..CALL_HEADER_SIZE + msg.len()].copy_from_slice(msg);

    // 3. Send to server mailbox.
    let deadline_ns = monotonic_ns().saturating_add(timeout_ns);
    let send_result = send_request(
        server_ep,
        server_pid,
        &call_buf[..CALL_HEADER_SIZE + msg.len()],
        deadline_ns,
    );
    if let Err(e) = send_result {
        if e == IpcError::Timeout {
            IPC_STATS.record(StatEvent::RpcTimeout);
        }
        unregister_ephemeral_reply_cap(reply_ep.get());
        channel_raw::mailbox_close(reply_ep);
        return Err(e);
    }

    // 4. Await reply on ephemeral mailbox.
    let mut raw_reply = [0u8; MAX_MSG_SIZE];
    let recv_result = recv_reply(reply_ep, server_pid, &mut raw_reply, deadline_ns);

    // 5. Release ephemeral reply capability and mailbox.
    unregister_ephemeral_reply_cap(reply_ep.get());
    channel_raw::mailbox_close(reply_ep);

    if recv_result == Err(IpcError::Timeout) {
        IPC_STATS.record(StatEvent::RpcTimeout);
    }
    let n = recv_result?;
    if n < CALL_HEADER_SIZE {
        return Err(IpcError::ProtocolError);
    }

    // Verify reply header.
    // SAFETY: n >= CALL_HEADER_SIZE, raw_reply is aligned.
    let reply_hdr: RawCallHeader =
        unsafe { core::ptr::read_unaligned(raw_reply.as_ptr() as *const RawCallHeader) };
    if reply_hdr.magic != CALL_MAGIC || reply_hdr.cookie != cookie {
        return Err(IpcError::ProtocolError);
    }

    let payload_len = reply_hdr.payload_len as usize;
    if payload_len > MAX_CALL_PAYLOAD || CALL_HEADER_SIZE.saturating_add(payload_len) > n {
        return Err(IpcError::ProtocolError);
    }
    let copy_len = payload_len.min(reply_buf.len());
    if copy_len > 0 {
        reply_buf[..copy_len]
            .copy_from_slice(&raw_reply[CALL_HEADER_SIZE..CALL_HEADER_SIZE + copy_len]);
    }
    Ok(copy_len)
}

// ─────────────────────────────────────────────────────────────────────────────
// Server helpers: parse / construct replies
// ─────────────────────────────────────────────────────────────────────────────

/// Result of parsing a message received via a server's mailbox.
#[cfg(test)]
pub struct CallRequest<'a> {
    /// Request payload (without header).
    pub payload: &'a [u8],
    /// Correlation cookie (to copy into reply).
    pub cookie: u64,
    /// Reply endpoint (extracted from trailing bytes).
    pub reply_ep: Option<EndpointId>,
}

/// Parses a received raw message (server side).
///
/// Returns `None` if `buf` is not a valid call_raw message.
#[cfg(test)]
pub fn parse_call<'a>(buf: &'a [u8]) -> Option<CallRequest<'a>> {
    if buf.len() < CALL_HEADER_SIZE {
        return None;
    }
    // SAFETY: buf.len() >= CALL_HEADER_SIZE.
    let hdr: RawCallHeader =
        unsafe { core::ptr::read_unaligned(buf.as_ptr() as *const RawCallHeader) };
    if hdr.magic != CALL_MAGIC {
        return None;
    }

    let payload_len = hdr.payload_len as usize;
    if buf.len() < CALL_HEADER_SIZE + payload_len {
        return None;
    }

    let reply_ep = EndpointId::new(hdr.reply_ep);

    Some(CallRequest {
        payload: &buf[CALL_HEADER_SIZE..CALL_HEADER_SIZE + payload_len],
        cookie: hdr.cookie,
        reply_ep,
    })
}

/// Constructs and sends a reply towards `reply_ep` (server side).
#[cfg(test)]
pub fn send_reply(reply_ep: EndpointId, cookie: u64, reply_data: &[u8]) -> Result<(), IpcError> {
    if reply_data.len() > MAX_CALL_PAYLOAD {
        return Err(IpcError::MessageTooLarge);
    }

    let header = RawCallHeader {
        magic: CALL_MAGIC,
        payload_len: reply_data.len() as u32,
        cookie,
        reply_ep: reply_ep.get(),
    };

    let mut buf = [0u8; MAX_MSG_SIZE];
    // SAFETY: repr(C) + buf large enough.
    unsafe {
        core::ptr::write_unaligned(buf.as_mut_ptr() as *mut RawCallHeader, header);
    }
    buf[CALL_HEADER_SIZE..CALL_HEADER_SIZE + reply_data.len()].copy_from_slice(reply_data);

    channel_raw::send_raw(reply_ep, &buf[..CALL_HEADER_SIZE + reply_data.len()], 0).map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_call_preserves_reply_endpoint() {
        let reply_ep = EndpointId::new(0x1234_5678).unwrap();
        let header = RawCallHeader {
            magic: CALL_MAGIC,
            payload_len: 4,
            cookie: 0xAA55,
            reply_ep: reply_ep.get(),
        };
        let mut buf = [0u8; CALL_HEADER_SIZE + 4];
        // SAFETY: `buf` is large enough to hold `repr(C)` header.
        unsafe {
            core::ptr::write_unaligned(buf.as_mut_ptr() as *mut RawCallHeader, header);
        }
        buf[CALL_HEADER_SIZE..CALL_HEADER_SIZE + 4].copy_from_slice(b"ping");

        let req = parse_call(&buf).expect("valid call");
        assert_eq!(req.cookie, 0xAA55);
        assert_eq!(req.payload, b"ping");
        assert_eq!(req.reply_ep, Some(reply_ep));
    }

    /// Next request. `recv_raw` gives up after a number of turns, not after a time: on a
    /// loaded machine that is well before the client had a chance to run.
    fn next_request(ep: EndpointId, buf: &mut [u8]) -> usize {
        let start = std::time::Instant::now();
        loop {
            match channel_raw::recv_raw(ep, buf, 0) {
                Err(IpcError::Timeout) if start.elapsed().as_secs() < 30 => {
                    std::thread::yield_now()
                }
                result => return result.expect("recv request"),
            }
        }
    }

    #[test]
    fn test_call_raw_roundtrip() {
        let server_ep = EndpointId::new(0x4242).unwrap();
        assert!(channel_raw::mailbox_open(server_ep));

        let worker = std::thread::spawn(move || {
            let mut buf = [0u8; MAX_MSG_SIZE];
            let n = next_request(server_ep, &mut buf);
            let request = parse_call(&buf[..n]).expect("parse request");
            let reply_ep = request.reply_ep.expect("reply endpoint");
            send_reply(reply_ep, request.cookie, request.payload).expect("send reply");
            channel_raw::mailbox_close(server_ep);
        });

        let mut reply = [0u8; 16];
        let n = call_raw(server_ep, b"exo", &mut reply).expect("call succeeds");
        assert_eq!(&reply[..n], b"exo");
        worker.join().expect("worker exits");
    }

    #[test]
    fn test_call_raw_roundtrip_stress() {
        let server_ep = EndpointId::new(0x4343).unwrap();
        assert!(channel_raw::mailbox_open(server_ep));

        let worker = std::thread::spawn(move || {
            let mut iter = 0u32;
            while iter < 128 {
                let mut buf = [0u8; MAX_MSG_SIZE];
                let n = next_request(server_ep, &mut buf);
                let request = parse_call(&buf[..n]).expect("parse request");
                let reply_ep = request.reply_ep.expect("reply endpoint");
                send_reply(reply_ep, request.cookie, request.payload).expect("send reply");
                iter = iter.wrapping_add(1);
            }
            channel_raw::mailbox_close(server_ep);
        });

        let mut iter = 0u32;
        while iter < 128 {
            let mut payload = [0u8; 8];
            payload[..4].copy_from_slice(&iter.to_le_bytes());
            let mut reply = [0u8; 8];
            let n = call_raw(server_ep, &payload[..4], &mut reply).expect("call succeeds");
            assert_eq!(n, 4);
            assert_eq!(&reply[..4], &payload[..4]);
            iter = iter.wrapping_add(1);
        }

        worker.join().expect("worker exits");
    }

    /// Nobody is there to answer: 300 s of waiting would change nothing.
    #[test]
    fn a_server_that_has_ended_is_noticed_at_once() {
        const ENDED: u32 = 3_999_999;
        let server_ep = EndpointId::new(0x4444).unwrap();
        assert!(channel_raw::mailbox_open(server_ep));
        let start = std::time::Instant::now();
        let mut reply = [0u8; 8];
        assert_eq!(call_raw_for_pids(server_ep, 0, ENDED, b"exo", &mut reply), Err(IpcError::Closed));
        // The same for one that ends with the request in its hands.
        let reply_ep = EndpointId::new((1 << 63) | 0x4444).unwrap();
        assert!(channel_raw::mailbox_open(reply_ep));
        let mut raw = [0u8; MAX_MSG_SIZE];
        let deadline = monotonic_ns() + CALL_TIMEOUT_NS;
        assert_eq!(recv_reply(reply_ep, ENDED, &mut raw, deadline), Err(IpcError::Closed));
        // Its last answer is not lost.
        assert!(channel_raw::send_raw(reply_ep, b"last", RAW_NOWAIT).is_ok());
        assert_eq!(recv_reply(reply_ep, ENDED, &mut raw, deadline), Ok(4));
        assert!(start.elapsed().as_secs() < 5);
        channel_raw::mailbox_close(reply_ep);
        channel_raw::mailbox_close(server_ep);
    }

    #[test]
    fn a_caller_that_is_killed_does_not_wait_for_a_silent_server() {
        let server_ep = EndpointId::new(0x4545).unwrap();
        assert!(channel_raw::mailbox_open(server_ep));
        CALLER_IS_ENDING.store(true, Ordering::Release);
        let mut reply = [0u8; 8];
        let got = call_raw_with_timeout(server_ep, 0, 0, b"exo", &mut reply, 2_000_000_000);
        CALLER_IS_ENDING.store(false, Ordering::Release);
        assert_eq!(got, Err(IpcError::Interrupted));
        // The request had left: the server still gets it.
        assert!(channel_raw::is_message_waiting(server_ep));
        channel_raw::mailbox_close(server_ep);
    }

    /// What `exo_perf_read` shows to programs.
    #[test]
    fn calls_and_what_goes_nowhere_are_counted() {
        let server_ep = EndpointId::new(0x4646).unwrap();
        assert!(channel_raw::mailbox_open(server_ep));
        let before = crate::ipc::ipc_stats_snapshot();
        let mut reply = [0u8; 8];
        assert_eq!(call_raw_with_timeout(server_ep, 0, 0, b"exo", &mut reply, 1_000_000), Err(IpcError::Timeout));
        while channel_raw::send_raw(server_ep, b"full", RAW_NOWAIT).is_ok() {}
        let after = crate::ipc::ipc_stats_snapshot();
        assert_eq!(after.rpc_calls(), before.rpc_calls() + 1);
        assert_eq!(after.rpc_timeouts(), before.rpc_timeouts() + 1);
        assert_eq!(after.messages_dropped(), before.messages_dropped() + 1);
        channel_raw::mailbox_close(server_ep);
    }

    #[test]
    fn test_fix02_ephemeral_reply_cap_is_bound_and_single_use() {
        let ep = (1u64 << 63) | 0x55AA_1234;
        unregister_ephemeral_reply_cap(ep);
        // Unregistered bit-63 endpoint is rejected for any caller.
        assert!(!is_ephemeral_reply_authorized(ep, 25));
        assert!(!consume_ephemeral_reply_cap(ep, 25));

        // Bound to server PID 5: unauthorized PID 25 is rejected, PID 5 succeeds once.
        assert!(register_ephemeral_reply_cap(ep, 18, 5));
        assert!(!is_ephemeral_reply_authorized(ep, 25));
        assert!(!consume_ephemeral_reply_cap(ep, 25));
        assert!(is_ephemeral_reply_authorized(ep, 5));
        assert!(consume_ephemeral_reply_cap(ep, 5));
        // Second use (replay) must fail.
        assert!(!is_ephemeral_reply_authorized(ep, 5));
        assert!(!consume_ephemeral_reply_cap(ep, 5));

        // Unpredictable cookies are non-zero and distinct.
        let c1 = next_cookie();
        let c2 = next_cookie();
        assert_ne!(c1, 0);
        assert_ne!(c2, 0);
        assert_ne!(c1, c2);
        assert_ne!(c2, c1.wrapping_add(1));
    }
}
