#![cfg_attr(target_os = "none", no_std)]
#![cfg_attr(target_os = "none", no_main)]

//! # `scheduler_server` — Stratum 1 Scheduling Policy & RT Admission Server (Endpoint `8`)
//!
//! Thin single-threaded IPC event loop wrapping `exo_scheduler_server::SchedulerService`
//! with bounded replies, zero-before-recv scrubbing, and respawn-friendly panic exit semantics.

#[cfg(target_os = "none")]
use core::cell::UnsafeCell;
#[cfg(target_os = "none")]
use exo_scheduler_server::protocol::{
    current_pid, recv_request, register_endpoint, send_reply, SchedulerRequest,
};
#[cfg(target_os = "none")]
use exo_scheduler_server::{dispatch_request_with, KernelSchedulerOps, SchedulerService};
#[cfg(target_os = "none")]
use exo_syscall_abi as syscall;

#[cfg(target_os = "none")]
struct SchedulerServiceCell(UnsafeCell<SchedulerService>);

// SAFETY: INVARIANT: `scheduler_server` is strictly single-threaded (no thread creation or ISR);
// all `UnsafeCell` access to `SCHEDULER_SERVICE` is serialized on the main IPC loop.
#[cfg(target_os = "none")]
unsafe impl Sync for SchedulerServiceCell {}

#[cfg(target_os = "none")]
static SCHEDULER_SERVICE: SchedulerServiceCell =
    SchedulerServiceCell(UnsafeCell::new(SchedulerService::new()));

#[cfg(target_os = "none")]
#[inline]
fn service_mut() -> &'static mut SchedulerService {
    // SAFETY: Single-threaded event loop invariant — `_start` is the sole caller and
    // finishes each request before acquiring the next mutable borrow.
    unsafe { &mut *SCHEDULER_SERVICE.0.get() }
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
    if !register_endpoint() {
        syscall::boot_log(b"scheduler_server: register failed\n");
        exit_failed();
    }
    syscall::boot_log(b"scheduler_server: ready\n");

    let self_pid = current_pid();
    let service = service_mut();
    let mut ops = KernelSchedulerOps;
    let mut request = SchedulerRequest::zeroed();

    loop {
        let payload_len = match recv_request(&mut request) {
            Ok(Some(len)) => len,
            Ok(None) | Err(_) => continue,
        };

        let reply = dispatch_request_with(
            service,
            &mut ops,
            request.sender_pid,
            self_pid,
            request.msg_type,
            &request.payload[..payload_len],
        );
        let _ = send_reply(request.sender_pid, &reply);
    }
}

#[cfg(not(target_os = "none"))]
fn main() {}

#[cfg(target_os = "none")]
exo_syscall_abi::ring1_nostd_panic_handler!(b"scheduler_server: PANIC!\n");
