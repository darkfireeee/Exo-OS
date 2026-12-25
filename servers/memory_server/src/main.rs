#![no_std]
#![no_main]

//! # memory_server — Stratum 1 Memory Control Plane (endpoint `5`)
//!
//! Exposes a memory control plane consistent with GI-06:
//! - bounded per-PID memory quotas (256 MiB default, tunable by `init_server`);
//! - anonymous private regions mapped via kernel `SYS_EXO_MEM_MAP_PID` (strict W^X);
//! - opaque entropy-seeded region handles rather than physical addresses;
//! - zero-copy SHM sub-service with strict ACLs and consistent multi-peer `mprotect`;
//! - dead-PID reclamation (`MEMORY_MSG_CLEANUP_PID`) and telemetry (`MEMORY_MSG_STATS`).

use exo_memory_server::ipc_bridge::{
    current_pid, recv_request, register_endpoint, seed_handle_entropy, send_reply, MemoryRequest,
};
use exo_memory_server::mmap_service::MemoryService;
use exo_syscall_abi as syscall;
use spin::Mutex;

static MEMORY_SERVICE: Mutex<MemoryService> = Mutex::new(MemoryService::new());

#[no_mangle]
pub extern "C" fn _start() -> ! {
    syscall::boot_log(b"memory_server: boot\n");
    if !register_endpoint() {
        syscall::boot_log(b"memory_server: register failed\n");
        // SAFETY: `SYS_EXIT` terminates this process so `init_server` can respawn it.
        unsafe {
            let _ = syscall::syscall1(syscall::SYS_EXIT, 1);
        }
        loop {
            core::hint::spin_loop();
        }
    }
    syscall::boot_log(b"memory_server: registered\n");

    let entropy = seed_handle_entropy();
    MEMORY_SERVICE.lock().seed_entropy(entropy);
    let self_pid = current_pid();

    let mut request = MemoryRequest::zeroed();

    loop {
        let payload_len = match recv_request(&mut request) {
            Ok(Some(len)) => len,
            Ok(None) | Err(_) => continue,
        };

        let sender_pid = request.sender_pid;
        let sender_class = syscall::peer_service_class(sender_pid);
        let sender_restrictions = syscall::peer_restrictions(sender_pid);

        let reply = {
            let mut service = MEMORY_SERVICE.lock();
            exo_memory_server::dispatch_request(
                &mut service,
                sender_pid,
                sender_class,
                sender_restrictions,
                self_pid,
                request.msg_type,
                &request.payload[..payload_len],
            )
        };

        if sender_pid != 0 {
            let _ = send_reply(sender_pid, &reply);
        }
    }
}

exo_syscall_abi::ring1_nostd_panic_handler!(b"memory_server: panic\n");
