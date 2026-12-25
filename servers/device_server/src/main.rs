#![no_std]
#![no_main]

//! # device_server — Stratum 1 GI-03 Device Control Plane (endpoint `6`)
//!
//! Coordinates the lifecycle of Ring 1 hardware drivers:
//! - PCI device registry and bridge topology (`SYS_PCI_SET_TOPOLOGY`);
//! - strict class/confinement claim validation and Ring 0 issuance (`SYS_PCI_CLAIM`);
//! - multi-device ownership release with dead-driver reclamation;
//! - IOMMU fault ledger, supervisor-gated hotplug queue, and capped power backoff.

use exo_device_server::protocol::{
    current_pid, recv_request, register_endpoint, send_reply, DeviceRequest,
};
use exo_device_server::{DeviceService, DispatchContext};
use exo_syscall_abi as syscall;
use spin::Mutex;

static DEVICE_SERVICE: Mutex<DeviceService> = Mutex::new(DeviceService::new());

#[no_mangle]
pub extern "C" fn _start() -> ! {
    syscall::boot_log(b"device_server: boot\n");
    if !register_endpoint() {
        syscall::boot_log(b"device_server: register failed\n");
        // SAFETY: `SYS_EXIT` terminates this process so `init_server` can respawn it.
        unsafe {
            let _ = syscall::syscall1(syscall::SYS_EXIT, 1);
        }
        loop {
            core::hint::spin_loop();
        }
    }
    syscall::boot_log(b"device_server: registered\n");

    let self_pid = current_pid();
    let mut request = DeviceRequest::zeroed();

    loop {
        let payload_len = match recv_request(&mut request) {
            Ok(Some(len)) => len,
            Ok(None) | Err(_) => continue,
        };

        let sender_pid = request.sender_pid;
        let ctx = DispatchContext {
            sender_pid,
            sender_class: syscall::peer_service_class(sender_pid),
            sender_restrictions: syscall::peer_restrictions(sender_pid),
            self_pid,
        };

        let reply = {
            let mut service = DEVICE_SERVICE.lock();
            exo_device_server::dispatch_request(
                &mut service,
                ctx,
                request.msg_type,
                &request.payload[..payload_len],
            )
        };

        if sender_pid != 0 {
            let _ = send_reply(sender_pid, &reply);
        }
    }
}

exo_syscall_abi::ring1_nostd_panic_handler!(b"device_server: panic\n");
