#![no_std]
#![no_main]

//! # memory_server — Ring 1 memory policy
//!
//! This server exposes a memory control plane consistent with GI-06:
//! - per-PID quotas;
//! - anonymous regions locally backed by `mmap`;
//! - opaque handles rather than physical addresses;
//! - SHM control sub-service for shareable regions.

use spin::Mutex;

mod allocator;
mod ipc_bridge;
mod mmap_service;
mod shm_server;

use ipc_bridge::{
    register_endpoint, send_heartbeat, send_reply, MemoryReply, MemoryRequest, MEMORY_MSG_ALLOC,
    MEMORY_MSG_FREE, MEMORY_MSG_HEARTBEAT, MEMORY_MSG_PROTECT, MEMORY_MSG_QUERY,
    MEMORY_MSG_QUOTA_QUERY, MEMORY_MSG_QUOTA_SET, MEMORY_MSG_SHM_ATTACH, MEMORY_MSG_SHM_CREATE,
    MEMORY_MSG_SHM_DESTROY,
};
use mmap_service::MemoryService;

static MEMORY_SERVICE: Mutex<MemoryService> = Mutex::new(MemoryService::new());

#[no_mangle]
pub extern "C" fn _start() -> ! {
    register_endpoint();

    let mut request = MemoryRequest::zeroed();

    loop {
        match ipc_bridge::recv_request(&mut request) {
            Ok(true) => {}
            Ok(false) => continue,
            Err(_) => continue,
        }

        let reply = dispatch(&request);
        let _ = send_reply(request.sender_pid, &reply);
    }
}

fn dispatch(request: &MemoryRequest) -> MemoryReply {
    if request.msg_type == MEMORY_MSG_HEARTBEAT {
        return send_heartbeat();
    }

    let mut service = MEMORY_SERVICE.lock();

    match request.msg_type {
        MEMORY_MSG_ALLOC => {
            // FIX-APP-04 (Security_Application_Audit §GAP-04): handle_alloc allocates
            // exclusively in the address space of request.sender_pid.
            if request.sender_pid == 0 {
                MemoryReply::error(exo_syscall_abi::EACCES)
            } else {
                service.handle_alloc(request.sender_pid, &request.payload)
            }
        }
        MEMORY_MSG_FREE => {
            // FIX-APP-04: free allowed by the owner or init_server (PID 1).
            service.handle_free(request.sender_pid, &request.payload)
        }
        MEMORY_MSG_PROTECT => {
            // FIX-APP-04: cross-PID mprotect requires PID 1 (init).
            service.handle_protect(request.sender_pid, &request.payload)
        }
        MEMORY_MSG_QUERY => service.handle_query(request.sender_pid, &request.payload),
        MEMORY_MSG_SHM_CREATE => {
            shm_server::handle_create(&mut service, request.sender_pid, &request.payload)
        }
        MEMORY_MSG_SHM_ATTACH => {
            shm_server::handle_attach(&mut service, request.sender_pid, &request.payload)
        }
        MEMORY_MSG_SHM_DESTROY => {
            shm_server::handle_destroy(&mut service, request.sender_pid, &request.payload)
        }
        MEMORY_MSG_QUOTA_SET => service.handle_quota_set(request.sender_pid, &request.payload),
        MEMORY_MSG_QUOTA_QUERY => service.handle_quota_query(request.sender_pid, &request.payload),
        _ => MemoryReply::error(exo_syscall_abi::EINVAL),
    }
}

exo_syscall_abi::ring1_panic_exit_handler!(b"");
