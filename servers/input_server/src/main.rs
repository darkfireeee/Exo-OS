#![cfg_attr(target_os = "none", no_std)]
#![cfg_attr(target_os = "none", no_main)]

//! # `input_server` — Stratum 1 Input Event Broker & Seat Focus Guardian (Endpoint `11`)
//!
//! Thin single-threaded IPC event loop wrapping `exo_input_server::InputService` with
//! bounded non-deadlocking replies and respawn-friendly panic exit semantics.

#[cfg(target_os = "none")]
use core::cell::UnsafeCell;
#[cfg(target_os = "none")]
use exo_input_server::protocol::{
    current_pid, recv_request, send_input_reply, IPC_REPLY_TIMEOUT_MS, SERVER_ENDPOINT_ID,
};
#[cfg(target_os = "none")]
use exo_input_server::{dispatch_request, DispatchContext, InputService};
#[cfg(target_os = "none")]
use exo_syscall_abi as syscall;

#[cfg(target_os = "none")]
struct InputServiceCell(UnsafeCell<InputService>);

// SAFETY: INVARIANT: `input_server` is strictly single-threaded (no thread creation or ISR);
// all `UnsafeCell` access to `INPUT_SERVICE` is serialized on the main IPC loop.
#[cfg(target_os = "none")]
unsafe impl Sync for InputServiceCell {}

#[cfg(target_os = "none")]
static INPUT_SERVICE: InputServiceCell = InputServiceCell(UnsafeCell::new(InputService::new()));

#[cfg(target_os = "none")]
#[inline]
fn service_mut() -> &'static mut InputService {
    // SAFETY: Single-threaded event loop invariant — `_start` is the sole caller and
    // finishes each request before acquiring the next mutable borrow.
    unsafe { &mut *INPUT_SERVICE.0.get() }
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
#[no_mangle]
pub extern "C" fn _start() -> ! {
    syscall::boot_log(b"input_server: boot\n");
    if !syscall::register_endpoint(b"input_server", SERVER_ENDPOINT_ID) {
        syscall::boot_log(b"input_server: register failed\n");
        exit_failed();
    }
    syscall::boot_log(b"input_server: registered\n");

    let self_pid = current_pid();
    let svc = service_mut();
    let mut req = syscall::InputRequest::default();

    loop {
        let received_bytes = match recv_request(&mut req) {
            Ok(Some(len)) => len,
            Ok(None) | Err(_) => continue,
        };

        let sender_pid = req.sender_pid;
        let ctx = DispatchContext {
            sender_pid,
            sender_class: syscall::peer_service_class(sender_pid),
            sender_restrictions: syscall::peer_restrictions(sender_pid),
            self_pid,
        };

        let outcome = dispatch_request(svc, ctx, &req, received_bytes);
        if outcome.reply_target != 0 {
            let _ = send_input_reply(outcome.reply_target, &outcome.reply, IPC_REPLY_TIMEOUT_MS);
        }
    }
}

#[cfg(not(target_os = "none"))]
fn main() {}

#[cfg(target_os = "none")]
exo_syscall_abi::ring1_nostd_panic_handler!(b"input_server: PANIC!\n");
