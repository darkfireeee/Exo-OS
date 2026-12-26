#![cfg_attr(target_os = "none", no_std)]
#![cfg_attr(target_os = "none", no_main)]

//! # `tty_server` — Stratum 1 TTY Line Discipline & Foreground Session Server (Endpoint `12`)
//!
//! Thin single-threaded IPC event loop wrapping `exo_tty_server::TtyService` with
//! bounded non-deadlocking replies, zero-before-recv scrubbing, and respawn-friendly
//! panic exit semantics.

#[cfg(target_os = "none")]
use core::cell::UnsafeCell;
#[cfg(target_os = "none")]
use core::sync::atomic::{AtomicBool, Ordering};
#[cfg(target_os = "none")]
use exo_syscall_abi as syscall;
#[cfg(target_os = "none")]
use exo_tty_server::protocol::{
    current_pid, recv_raw_message, send_raw_call_reply, send_tty_reply, IPC_ATTACH_TIMEOUT_MS,
    IPC_PEER_TIMEOUT_MS, SERVER_ENDPOINT_ID, TTY_INPUT_STREAM_CHANNEL,
};
#[cfg(target_os = "none")]
use exo_tty_server::{TtyOps, TtyService};

#[cfg(target_os = "none")]
const INPUT_DRAIN_LIMIT: usize = 32;
#[cfg(target_os = "none")]
const FB_SEND_RETRY_LIMIT: usize = 256;

#[cfg(target_os = "none")]
static FB_ENDPOINT_CACHED: AtomicBool = AtomicBool::new(false);

#[cfg(target_os = "none")]
struct TtyServiceCell(UnsafeCell<TtyService>);

// SAFETY: INVARIANT: `tty_server` is strictly single-threaded (no thread creation or ISR);
// all `UnsafeCell` access to `TTY_SERVICE` is serialized on the main IPC loop.
#[cfg(target_os = "none")]
unsafe impl Sync for TtyServiceCell {}

#[cfg(target_os = "none")]
static TTY_SERVICE: TtyServiceCell = TtyServiceCell(UnsafeCell::new(TtyService::new()));

#[cfg(target_os = "none")]
#[inline]
fn service_mut() -> &'static mut TtyService {
    // SAFETY: Single-threaded event loop invariant — `_start` is the sole caller and
    // finishes each frame before acquiring the next mutable borrow.
    unsafe { &mut *TTY_SERVICE.0.get() }
}

#[cfg(target_os = "none")]
fn exit_failed() -> ! {
    // SAFETY: Terminates this process with exit code 127 so `init_server` detects and respawns it.
    unsafe {
        let _ = syscall::syscall1(syscall::SYS_EXIT, 127);
        let _ = syscall::syscall1(syscall::SYS_EXIT_GROUP, 127);
    }
    loop {
        core::hint::spin_loop();
    }
}

#[cfg(target_os = "none")]
#[inline]
fn debug_log(bytes: &[u8]) {
    if bytes.is_empty() {
        return;
    }
    // SAFETY: `bytes` is a valid readable slice for the duration of `SYS_EXO_LOG`.
    unsafe {
        let _ = syscall::syscall3(
            syscall::SYS_EXO_LOG,
            bytes.as_ptr() as u64,
            bytes.len() as u64,
            1,
        );
    }
}

#[cfg(target_os = "none")]
fn fb_endpoint_ready() -> bool {
    if FB_ENDPOINT_CACHED.load(Ordering::Acquire) {
        return true;
    }
    let name = b"fb_server";
    // SAFETY: `name` is a valid static byte slice for `SYS_IPC_LOOKUP`.
    let rc = unsafe {
        syscall::syscall3(
            syscall::SYS_IPC_LOOKUP,
            name.as_ptr() as u64,
            name.len() as u64,
            0,
        )
    };
    if rc == syscall::FB_SERVER_ENDPOINT as i64 {
        FB_ENDPOINT_CACHED.store(true, Ordering::Release);
        true
    } else {
        false
    }
}

#[cfg(target_os = "none")]
fn fb_write_all(bytes: &[u8]) -> bool {
    if bytes.is_empty() {
        return true;
    }
    debug_log(bytes);
    if !fb_endpoint_ready() {
        return false;
    }
    let send_flags = syscall::ipc_send_timeout_flags(IPC_PEER_TIMEOUT_MS);
    let mut done = 0usize;
    while done < bytes.len() {
        let n = core::cmp::min(bytes.len() - done, syscall::FB_TEXT_MAX);
        let mut req = syscall::FbRequest::zeroed();
        req.msg_type = syscall::FB_MSG_WRITE;
        req.a = n as u64;
        req.reply_endpoint = 0;
        req.data[..n].copy_from_slice(&bytes[done..done + n]);
        let mut retries = 0usize;
        loop {
            // SAFETY: `req` is a valid stack `FbRequest` sent with a bounded timeout.
            let rc = unsafe {
                syscall::syscall6(
                    syscall::SYS_IPC_SEND,
                    syscall::FB_SERVER_ENDPOINT,
                    &req as *const syscall::FbRequest as u64,
                    core::mem::size_of::<syscall::FbRequest>() as u64,
                    send_flags,
                    0,
                    0,
                )
            };
            if rc >= 0 {
                break;
            }
            if (rc != syscall::EAGAIN && rc != syscall::ETIMEDOUT)
                || retries >= FB_SEND_RETRY_LIMIT
            {
                return false;
            }
            retries += 1;
            // SAFETY: `SYS_SCHED_YIELD` takes no pointer arguments.
            unsafe {
                let _ = syscall::syscall0(syscall::SYS_SCHED_YIELD);
            }
        }
        done += n;
    }
    true
}

#[cfg(target_os = "none")]
struct KernelTtyOps;

#[cfg(target_os = "none")]
impl TtyOps for KernelTtyOps {
    fn console_write(&mut self, bytes: &[u8]) {
        if !bytes.is_empty() {
            let _ = fb_write_all(bytes);
        }
    }

    fn play_bell(&mut self) {
        let req = syscall::AudioRequest {
            sender_pid: current_pid(),
            msg_type: syscall::AUDIO_MSG_BEEP,
            reply_endpoint: 0,
            a: 800,
            b: 100,
            _reserved: [0; 16],
        };
        let flags = syscall::ipc_send_timeout_flags(IPC_PEER_TIMEOUT_MS);
        // SAFETY: `req` is a valid stack `AudioRequest` sent with a bounded timeout so an
        // absent or stalled `audio_server` can never deadlock `tty_server`.
        unsafe {
            let _ = syscall::syscall6(
                syscall::SYS_IPC_SEND,
                syscall::AUDIO_SERVER_ENDPOINT,
                &req as *const syscall::AudioRequest as u64,
                core::mem::size_of::<syscall::AudioRequest>() as u64,
                flags,
                0,
                0,
            );
        }
    }

    fn send_signal(&mut self, pid: u32, sig: u32) -> i64 {
        // SAFETY: `SYS_KILL` takes only integer PID and signal number arguments.
        unsafe { syscall::syscall2(syscall::SYS_KILL, pid as u64, sig as u64) }
    }

    fn send_group_signal(&mut self, group: u32, sig: u32) -> i64 {
        // SAFETY: only numbers. A negative one is that of a group.
        unsafe { syscall::syscall2(syscall::SYS_KILL, -i64::from(group) as u64, sig as u64) }
    }

    fn send_raw_call_reply(&mut self, reply_ep: u64, cookie: u64, reply: &syscall::TtyReply) -> i64 {
        send_raw_call_reply(reply_ep, cookie, reply)
    }

    fn send_tty_reply(&mut self, sender_pid: u32, reply_ep: u64, reply: &syscall::TtyReply) -> i64 {
        send_tty_reply(sender_pid, reply_ep, reply)
    }

    fn peer_class(&self, pid: u32) -> u8 {
        syscall::peer_service_class(pid)
    }

    fn peer_restrictions(&self, pid: u32) -> u32 {
        syscall::peer_restrictions(pid)
    }
}

#[cfg(target_os = "none")]
fn register_input_stream(self_pid: u32) -> Option<u64> {
    if self_pid == 0 {
        return None;
    }
    let endpoint = ((self_pid as u64) << 32) | TTY_INPUT_STREAM_CHANNEL;
    let name = b"tty_input_stream";
    // SAFETY: `name` is a valid static byte slice and `endpoint` encodes `self_pid`.
    let rc = unsafe {
        syscall::syscall3(
            syscall::SYS_IPC_REGISTER,
            name.as_ptr() as u64,
            name.len() as u64,
            endpoint,
        )
    };
    if rc < 0 && rc != syscall::EEXIST {
        return None;
    }
    let req = syscall::InputRequest {
        sender_pid: self_pid,
        msg_type: syscall::INPUT_MSG_ATTACH,
        reply_endpoint: endpoint,
        event: syscall::InputEventWire::default(),
    };
    let flags = syscall::ipc_send_timeout_flags(IPC_ATTACH_TIMEOUT_MS);
    // SAFETY: `req` is a valid stack `InputRequest` sent with a bounded timeout.
    let attach_rc = unsafe {
        syscall::syscall6(
            syscall::SYS_IPC_SEND,
            syscall::INPUT_SERVER_ENDPOINT,
            &req as *const syscall::InputRequest as u64,
            core::mem::size_of::<syscall::InputRequest>() as u64,
            flags,
            0,
            0,
        )
    };
    if attach_rc < 0 {
        None
    } else {
        Some(endpoint)
    }
}

#[cfg(target_os = "none")]
fn drain_stream_input_events(endpoint: u64, svc: &mut TtyService, ops: &mut KernelTtyOps) {
    let mut drained = 0usize;
    while drained < INPUT_DRAIN_LIMIT {
        let mut reply = syscall::InputReply::default();
        // SAFETY: `reply` is a valid mutable stack buffer for `SYS_EXO_IPC_RECV_NB`.
        let rc = unsafe {
            syscall::syscall4(
                syscall::SYS_EXO_IPC_RECV_NB,
                endpoint,
                &mut reply as *mut syscall::InputReply as u64,
                core::mem::size_of::<syscall::InputReply>() as u64,
                0,
            )
        };
        if rc < core::mem::size_of::<syscall::InputReply>() as i64 {
            break;
        }
        if reply.status == 0 {
            svc.handle_input_event_with(ops, reply.event);
        }
        drained += 1;
    }
}

#[cfg(target_os = "none")]
#[no_mangle]
pub extern "C" fn _start() -> ! {
    syscall::boot_log(b"tty_server: boot\n");
    if !syscall::register_endpoint(b"tty_server", SERVER_ENDPOINT_ID) {
        syscall::boot_log(b"tty_server: register failed\n");
        exit_failed();
    }
    syscall::boot_log(b"tty_server: registered\n");

    let self_pid = current_pid();
    let svc = service_mut();
    let mut ops = KernelTtyOps;
    let mut input_endpoint = register_input_stream(self_pid);
    if input_endpoint.is_some() {
        syscall::boot_log(b"tty_server: input attached\n");
    } else {
        syscall::boot_log(b"tty_server: input attach pending\n");
    }

    let mut recv_buf = [0u8; syscall::IPC_KERNEL_MAX_MSG_SIZE];
    let mut input_watch = syscall::ServerWatch::new(syscall::INPUT_SERVER_ENDPOINT);
    loop {
        if input_watch.has_restarted() {
            input_endpoint = None;
        }
        if input_endpoint.is_none() {
            input_endpoint = register_input_stream(self_pid);
        }
        if let Some(ep) = input_endpoint {
            drain_stream_input_events(ep, svc, &mut ops);
        }

        let received = match recv_raw_message(&mut recv_buf) {
            Ok(Some(len)) => len,
            Ok(None) | Err(_) => continue,
        };
        svc.dispatch_frame_with(&mut ops, &recv_buf[..received]);
    }
}

#[cfg(not(target_os = "none"))]
fn main() {}

#[cfg(target_os = "none")]
exo_syscall_abi::ring1_nostd_panic_handler!(b"tty_server: PANIC!\n");
