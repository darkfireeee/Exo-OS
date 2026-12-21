#![no_std]

//! # exo-memory-server — Stratum 1 Memory Control Plane (`memory_server`, endpoint `5`)
//!
//! Provides per-PID memory quotas, anonymous private regions, zero-copy shared memory
//! (SHM) with strict ACLs, W^X protection enforcement, dead-PID reclamation, and
//! Zero-Trust confinement checks without heap allocation.

pub mod allocator;
pub mod ipc_bridge;
pub mod mmap_service;
pub mod shm_server;

use exo_syscall_abi as syscall;
use ipc_bridge::{
    MemoryReply, MEMORY_MSG_ALLOC, MEMORY_MSG_CLEANUP_PID, MEMORY_MSG_FREE, MEMORY_MSG_HEARTBEAT,
    MEMORY_MSG_PROTECT, MEMORY_MSG_QUERY, MEMORY_MSG_QUOTA_QUERY, MEMORY_MSG_QUOTA_SET,
    MEMORY_MSG_SHM_ATTACH, MEMORY_MSG_SHM_CREATE, MEMORY_MSG_SHM_DESTROY, MEMORY_MSG_STATS,
    SERVER_ENDPOINT_ID,
};
use mmap_service::{KernelMemoryOps, MemoryOps, MemoryService};

/// Dispatches an authenticated IPC request against `service` using `ops`.
///
/// Enforces global security invariants before invoking any handler:
/// 1. Rejects unauthenticated `sender_pid == 0` on all opcodes.
/// 2. Rejects `EXO_RESTRICT_SANDBOX_FULL` on all opcodes (including heartbeat).
/// 3. Rejects `EXO_RESTRICT_NO_RING1_CRITICAL_IPC` on all non-heartbeat opcodes
///    (`memory_server` is a critical Stratum 1 service).
pub fn dispatch_request_with<O: MemoryOps>(
    service: &mut MemoryService,
    ops: &mut O,
    sender_pid: u32,
    sender_class: u8,
    sender_restrictions: u32,
    self_pid: u32,
    msg_type: u32,
    payload: &[u8],
) -> MemoryReply {
    if sender_pid == 0 {
        service.record_denied();
        return MemoryReply::error(syscall::EACCES);
    }

    if (sender_restrictions & syscall::EXO_RESTRICT_SANDBOX_FULL) != 0 {
        service.record_denied();
        return MemoryReply::error(syscall::EPERM);
    }

    if msg_type == MEMORY_MSG_HEARTBEAT {
        let stats = service.stats_snapshot();
        return MemoryReply::ok(
            self_pid as u64,
            SERVER_ENDPOINT_ID,
            stats.active_regions as u64,
            stats.total_allocated_bytes,
        );
    }

    if (sender_restrictions & syscall::EXO_RESTRICT_NO_RING1_CRITICAL_IPC) != 0 {
        service.record_denied();
        return MemoryReply::error(syscall::EPERM);
    }

    let is_supervisor = sender_pid == 1 || sender_class == syscall::SVC_EXO_SHIELD;

    match msg_type {
        MEMORY_MSG_ALLOC => service.handle_alloc_with(ops, sender_pid, payload),
        MEMORY_MSG_FREE => service.handle_free_with(ops, sender_pid, payload),
        MEMORY_MSG_PROTECT => service.handle_protect_with(ops, sender_pid, payload),
        MEMORY_MSG_QUERY => service.handle_query(sender_pid, payload),
        MEMORY_MSG_SHM_CREATE => shm_server::handle_create_with(service, ops, sender_pid, payload),
        MEMORY_MSG_SHM_ATTACH => shm_server::handle_attach_with(service, ops, sender_pid, payload),
        MEMORY_MSG_SHM_DESTROY => shm_server::handle_destroy_with(service, ops, sender_pid, payload),
        MEMORY_MSG_QUOTA_SET => service.handle_quota_set(sender_pid, payload),
        MEMORY_MSG_QUOTA_QUERY => service.handle_quota_query(sender_pid, payload),
        MEMORY_MSG_CLEANUP_PID => {
            if let Ok(target_pid) = ipc_bridge::payload_u32(payload, 0) {
                if (self_pid != 0 && target_pid == self_pid)
                    || (target_pid > 2
                        && syscall::peer_service_class(target_pid) == syscall::SVC_IPC_BROKER)
                {
                    return MemoryReply::error(syscall::EINVAL);
                }
            }
            service.handle_cleanup_pid_with(ops, sender_pid, is_supervisor, payload)
        }
        MEMORY_MSG_STATS => {
            let allowed = sender_pid == 1
                || matches!(
                    sender_class,
                    syscall::SVC_INIT_SERVER
                        | syscall::SVC_EXO_SHIELD
                        | syscall::SVC_EXOSH
                        | syscall::SVC_EXO_COMPOSITOR
                );
            if !allowed {
                service.record_denied();
                return MemoryReply::error(syscall::EPERM);
            }
            service.handle_stats()
        }
        _ => MemoryReply::error(syscall::EINVAL),
    }
}

/// Bare-metal dispatch helper using `KernelMemoryOps`.
pub fn dispatch_request(
    service: &mut MemoryService,
    sender_pid: u32,
    sender_class: u8,
    sender_restrictions: u32,
    self_pid: u32,
    msg_type: u32,
    payload: &[u8],
) -> MemoryReply {
    let mut ops = KernelMemoryOps;
    dispatch_request_with(
        service,
        &mut ops,
        sender_pid,
        sender_class,
        sender_restrictions,
        self_pid,
        msg_type,
        payload,
    )
}
