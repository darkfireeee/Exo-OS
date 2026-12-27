#![no_std]

//! # exo-scheduler-server — Stratum 1 Scheduling Policy & RT Admission Server (Endpoint `8`)
//!
//! Mediates scheduling classes, nice priorities, bounded real-time utilization budgets
//! (`UTILIZATION_LIMIT_PPM = 950_000`), CPU affinity masks, and per-thread telemetry in
//! lockstep with Ring 0 `sys_setpriority`, `sys_sched_setscheduler`, and `sys_sched_setaffinity`.

mod ops;
mod real_time;
mod service;
mod settings;

pub use ops::{
    KernelSchedulerOps, SchedParam, SchedulerOps, is_init_authority, is_protected_pid,
    is_rt_privileged, is_supervisor, is_target_confined, posix_policy_and_param,
};
pub use service::{SchedulerService, SchedulerStatsSnapshot};

use exo_syscall_abi as syscall;
use protocol::{
    SchedulerReply, SCHED_MSG_GET_STAT, SCHED_MSG_HEARTBEAT, SCHED_MSG_REALTIME_ADMIT,
    SCHED_MSG_REALTIME_RELEASE, SCHED_MSG_SET_AFFINITY, SCHED_MSG_SET_POLICY,
    SCHED_MSG_SET_PRIORITY, SCHED_MSG_STATS, SCHED_MSG_THREAD_REGISTER, SCHED_MSG_THREAD_UNREGISTER,
    SCHED_MSG_YIELD, SERVER_ENDPOINT_ID,
};

pub mod policy_advisor;
pub mod protocol;
pub mod realtime_admit;
pub mod stats_collector;
pub mod thread_table;

/// Dispatches a single validated scheduler IPC request with global Zero-Trust enforcement.
pub fn dispatch_request_with<O: SchedulerOps>(
    service: &mut SchedulerService,
    ops: &mut O,
    sender_pid: u32,
    self_pid: u32,
    msg_type: u32,
    payload: &[u8],
) -> SchedulerReply {
    if sender_pid == 0 {
        service.record_denied();
        return SchedulerReply::error(syscall::EACCES);
    }

    let restrictions = ops.peer_restrictions(sender_pid);
    if (restrictions & syscall::EXO_RESTRICT_SANDBOX_FULL) != 0 {
        service.record_denied();
        return SchedulerReply::error(syscall::EPERM);
    }

    if msg_type == SCHED_MSG_HEARTBEAT {
        return SchedulerReply::ok(
            self_pid as u64,
            SERVER_ENDPOINT_ID,
            service.threads.active_count() as u64,
            service.realtime.total_utilization_ppm(),
        );
    }

    if (restrictions & syscall::EXO_RESTRICT_NO_RING1_CRITICAL_IPC) != 0 {
        service.record_denied();
        return SchedulerReply::error(syscall::EPERM);
    }

    let sender_class = ops.peer_class(sender_pid);
    match msg_type {
        SCHED_MSG_THREAD_REGISTER => {
            service.handle_register(ops, sender_pid, sender_class, self_pid, payload)
        }
        SCHED_MSG_SET_PRIORITY => {
            service.handle_set_priority(ops, sender_pid, sender_class, self_pid, payload)
        }
        SCHED_MSG_SET_POLICY => {
            service.handle_set_policy(ops, sender_pid, sender_class, self_pid, payload)
        }
        SCHED_MSG_SET_AFFINITY => {
            service.handle_set_affinity(ops, sender_pid, sender_class, self_pid, payload)
        }
        SCHED_MSG_YIELD => service.handle_yield(sender_pid, payload),
        SCHED_MSG_GET_STAT => service.handle_get_stat(sender_pid, sender_class, payload),
        SCHED_MSG_REALTIME_ADMIT => {
            service.handle_realtime_admit(ops, sender_pid, sender_class, self_pid, payload)
        }
        SCHED_MSG_REALTIME_RELEASE => {
            service.handle_realtime_release(ops, sender_pid, sender_class, self_pid, payload)
        }
        SCHED_MSG_THREAD_UNREGISTER => {
            service.handle_unregister(ops, sender_pid, sender_class, self_pid, payload)
        }
        SCHED_MSG_STATS => service.handle_stats(sender_pid, sender_class),
        _ => {
            service.record_denied();
            SchedulerReply::error(syscall::EINVAL)
        }
    }
}
