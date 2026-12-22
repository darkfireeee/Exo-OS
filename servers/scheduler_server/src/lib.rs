#![no_std]

//! # exo-scheduler-server — Stratum 1 Scheduling Policy & RT Admission Server (Endpoint `8`)
//!
//! Mediates scheduling classes, nice priorities, bounded real-time utilization budgets
//! (`UTILIZATION_LIMIT_PPM = 950_000`), CPU affinity masks, and per-thread telemetry in
//! lockstep with Ring 0 `sys_setpriority`, `sys_sched_setscheduler`, and `sys_sched_setaffinity`.

pub mod policy_advisor;
pub mod protocol;
pub mod realtime_admit;
pub mod stats_collector;
pub mod thread_table;

use exo_syscall_abi as syscall;
use policy_advisor::{PolicyAdvisor, SchedulingClass};
use protocol::{
    read_i32, read_u32, read_u64, SchedulerReply, SCHED_MSG_GET_STAT, SCHED_MSG_HEARTBEAT,
    SCHED_MSG_REALTIME_ADMIT, SCHED_MSG_REALTIME_RELEASE, SCHED_MSG_SET_AFFINITY,
    SCHED_MSG_SET_POLICY, SCHED_MSG_SET_PRIORITY, SCHED_MSG_STATS, SCHED_MSG_THREAD_REGISTER,
    SCHED_MSG_THREAD_UNREGISTER, SCHED_MSG_YIELD, SERVER_ENDPOINT_ID,
};
use realtime_admit::RealtimeAdmission;
use stats_collector::StatsCollector;
use thread_table::{RegisterParams, ThreadTable};

/// POSIX `struct sched_param` ABI shared with Ring 0 `sys_sched_setscheduler`.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SchedParam {
    pub sched_priority: i32,
}

/// Converts a logical `SchedulingClass` and clamped `nice` into Ring 0 POSIX `SCHED_*`
/// constants (`kernel/src/scheduler/core/task.rs::SchedPolicy::from_posix`).
#[inline]
pub fn posix_policy_and_param(class: SchedulingClass, nice: i8) -> (u32, SchedParam) {
    match class {
        SchedulingClass::Cfs => (0, SchedParam { sched_priority: 0 }),
        SchedulingClass::Batch => (3, SchedParam { sched_priority: 0 }),
        SchedulingClass::Idle => (5, SchedParam { sched_priority: 0 }),
        SchedulingClass::Realtime => {
            let rt_prio = (50i32 - (nice as i32) * 2).clamp(1, 99);
            (2, SchedParam { sched_priority: rt_prio })
        }
        SchedulingClass::Deadline => (6, SchedParam { sched_priority: 0 }),
    }
}

/// Kernel/IPC side-effect abstraction so `SchedulerService` is 100% testable on host.
pub trait SchedulerOps {
    fn apply_priority(&mut self, tid: u32, nice: i8) -> Result<(), i64>;
    fn apply_policy(&mut self, tid: u32, class: SchedulingClass, nice: i8) -> Result<(), i64>;
    fn apply_affinity(&mut self, tid: u32, affinity_mask: u64) -> Result<(), i64>;
    fn peer_class(&self, pid: u32) -> u8;
    fn peer_restrictions(&self, pid: u32) -> u32;
}

/// Production Ring 0 syscall implementation of [`SchedulerOps`].
pub struct KernelSchedulerOps;

impl SchedulerOps for KernelSchedulerOps {
    fn apply_priority(&mut self, tid: u32, nice: i8) -> Result<(), i64> {
        // SAFETY: standard POSIX ABI `setpriority(PRIO_PROCESS=0, tid, nice)` with scalar arguments.
        let rc = unsafe {
            syscall::syscall3(
                syscall::SYS_SETPRIORITY,
                0,
                tid as u64,
                (nice as i64) as u64,
            )
        };
        if rc < 0 {
            Err(rc)
        } else {
            Ok(())
        }
    }

    fn apply_policy(&mut self, tid: u32, class: SchedulingClass, nice: i8) -> Result<(), i64> {
        let (posix_policy, param) = posix_policy_and_param(class, nice);
        // SAFETY: `param` points to a valid `#[repr(C)] SchedParam` alive for the syscall.
        let rc = unsafe {
            syscall::syscall3(
                syscall::SYS_SCHED_SETSCHEDULER,
                tid as u64,
                posix_policy as u64,
                &param as *const SchedParam as u64,
            )
        };
        if rc < 0 {
            Err(rc)
        } else {
            Ok(())
        }
    }

    fn apply_affinity(&mut self, tid: u32, affinity_mask: u64) -> Result<(), i64> {
        let mask = affinity_mask;
        // SAFETY: `&mask` points to a valid `u64` alive for the duration of `SYS_SCHED_SETAFFINITY`.
        let rc = unsafe {
            syscall::syscall3(
                syscall::SYS_SCHED_SETAFFINITY,
                tid as u64,
                core::mem::size_of::<u64>() as u64,
                &mask as *const u64 as u64,
            )
        };
        if rc < 0 {
            Err(rc)
        } else {
            Ok(())
        }
    }

    fn peer_class(&self, pid: u32) -> u8 {
        syscall::peer_service_class(pid)
    }

    fn peer_restrictions(&self, pid: u32) -> u32 {
        syscall::peer_restrictions(pid)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SchedulerStatsSnapshot {
    pub active_threads: u32,
    pub rt_threads: u32,
    pub total_utilization_ppm: u32,
    pub stats_entries: u32,
    pub denied_requests: u32,
}

/// Returns `true` iff `(sender_pid, sender_class)` is `init_server` (highest Stratum 1 authority).
#[inline]
pub const fn is_init_authority(sender_pid: u32, sender_class: u8) -> bool {
    sender_pid == 1 || sender_class == syscall::SVC_INIT_SERVER
}

/// Returns `true` iff `(sender_pid, sender_class)` is a Stratum 1 supervisor (`init_server` / `exo_shield`).
#[inline]
pub const fn is_supervisor(sender_pid: u32, sender_class: u8) -> bool {
    sender_pid == 1
        || matches!(
            sender_class,
            syscall::SVC_INIT_SERVER | syscall::SVC_EXO_SHIELD
        )
}

/// Returns `true` iff `(pid, class)` is a core control-plane service protected from
/// scheduling tampering by non-init peers (including this server's own `self_pid`).
#[inline]
pub const fn is_protected_pid(pid: u32, class: u8, self_pid: u32) -> bool {
    pid <= 2
        || (self_pid != 0 && pid == self_pid)
        || matches!(
            class,
            syscall::SVC_INIT_SERVER
                | syscall::SVC_IPC_BROKER
                | syscall::SVC_SCHEDULER_SERVER
                | syscall::SVC_EXO_SHIELD
        )
}

/// Returns `true` iff `restrictions` marks a target PID as confined/quarantined and
/// therefore ineligible for real-time (`Realtime` / `Deadline`) admission.
#[inline]
pub const fn is_target_confined(restrictions: u32) -> bool {
    (restrictions
        & (syscall::EXO_RESTRICT_SANDBOX_FULL | syscall::EXO_RESTRICT_NO_RING1_CRITICAL_IPC))
        != 0
}

/// Kernel-attested `ServiceClass` privilege check for real-time policies and negative `nice`.
#[inline]
pub const fn is_rt_privileged(sender_pid: u32, sender_class: u8, owner_pid: u32) -> bool {
    if sender_pid == 1 {
        return true;
    }
    if matches!(
        sender_class,
        syscall::SVC_INIT_SERVER
            | syscall::SVC_EXO_SHIELD
            | syscall::SVC_SCHEDULER_SERVER
            | syscall::SVC_VIRTIO_DRIVER
    ) {
        return true;
    }
    sender_pid == owner_pid
        && matches!(
            sender_class,
            syscall::SVC_AUDIO_SERVER | syscall::SVC_FB_SERVER | syscall::SVC_EXO_COMPOSITOR
        )
}

pub struct SchedulerService {
    advisor: PolicyAdvisor,
    threads: ThreadTable,
    realtime: RealtimeAdmission,
    stats: StatsCollector,
    denied_requests: u32,
}

impl Default for SchedulerService {
    fn default() -> Self {
        Self::new()
    }
}

impl SchedulerService {
    pub const fn new() -> Self {
        Self {
            advisor: PolicyAdvisor::new(),
            threads: ThreadTable::new(),
            realtime: RealtimeAdmission::new(),
            stats: StatsCollector::new(),
            denied_requests: 0,
        }
    }

    pub fn record_denied(&mut self) {
        self.denied_requests = self.denied_requests.saturating_add(1);
    }

    pub fn stats_snapshot(&self) -> SchedulerStatsSnapshot {
        SchedulerStatsSnapshot {
            active_threads: self.threads.active_count(),
            rt_threads: self.realtime.active_count(),
            total_utilization_ppm: self.realtime.total_utilization_ppm(),
            stats_entries: self.stats.active_count(),
            denied_requests: self.denied_requests,
        }
    }

    #[inline]
    fn can_manage_target<O: SchedulerOps>(
        &self,
        ops: &O,
        sender_pid: u32,
        sender_class: u8,
        self_pid: u32,
        owner_pid: u32,
        tid: u32,
    ) -> bool {
        if owner_pid == sender_pid {
            return true;
        }
        if !is_supervisor(sender_pid, sender_class) {
            return false;
        }
        if is_init_authority(sender_pid, sender_class) {
            return true;
        }
        !is_protected_pid(tid, ops.peer_class(tid), self_pid)
            && !is_protected_pid(owner_pid, ops.peer_class(owner_pid), self_pid)
    }

    fn handle_register<O: SchedulerOps>(
        &mut self,
        ops: &mut O,
        sender_pid: u32,
        sender_class: u8,
        self_pid: u32,
        payload: &[u8],
    ) -> SchedulerReply {
        let tid = match read_u32(payload, 0) {
            Ok(0) => sender_pid,
            Ok(value) => value,
            Err(err) => return SchedulerReply::error(err),
        };
        let raw_nice = match read_i32(payload, 4) {
            Ok(value) => value,
            Err(err) => return SchedulerReply::error(err),
        };
        let raw_class = match read_u32(payload, 8) {
            Ok(value) => value,
            Err(err) => return SchedulerReply::error(err),
        };
        let affinity_mask = match read_u64(payload, 16) {
            Ok(value) => value,
            Err(err) => return SchedulerReply::error(err),
        };
        let flags = match read_u32(payload, 24) {
            Ok(value) => value,
            Err(err) => return SchedulerReply::error(err),
        };

        let Some(class) = SchedulingClass::from_u32(raw_class) else {
            self.record_denied();
            return SchedulerReply::error(syscall::EINVAL);
        };

        let is_sup = is_supervisor(sender_pid, sender_class);
        if !is_sup && tid != sender_pid {
            self.record_denied();
            return SchedulerReply::error(syscall::EPERM);
        }
        if is_sup
            && tid != sender_pid
            && !is_init_authority(sender_pid, sender_class)
            && is_protected_pid(tid, ops.peer_class(tid), self_pid)
        {
            self.record_denied();
            return SchedulerReply::error(syscall::EPERM);
        }

        let existing = self.threads.snapshot_any(tid);
        let owner_pid = match existing {
            Some(prev) => {
                if !self.can_manage_target(ops, sender_pid, sender_class, self_pid, prev.pid, tid)
                {
                    self.record_denied();
                    return SchedulerReply::error(syscall::EPERM);
                }
                prev.pid
            }
            None => {
                if is_sup && tid != sender_pid {
                    tid
                } else {
                    sender_pid
                }
            }
        };

        let rt_priv = is_rt_privileged(sender_pid, sender_class, owner_pid);
        if class.is_realtime() {
            self.record_denied();
            // Unprivileged callers always see EPERM; RT-privileged callers must admit an
            // explicit `(runtime_us, period_us)` budget via `SCHED_MSG_SET_POLICY`.
            return SchedulerReply::error(if rt_priv {
                syscall::EINVAL
            } else {
                syscall::EPERM
            });
        }

        let profile = self.advisor.recommend(raw_nice, 8, class);
        if !rt_priv {
            let min_allowed_nice = existing.map(|e| e.nice.max(0)).unwrap_or(0);
            if profile.nice < min_allowed_nice {
                self.record_denied();
                return SchedulerReply::error(syscall::EPERM);
            }
        }

        if let Err(err) = self
            .threads
            .can_register(owner_pid, tid, is_sup, !is_sup)
        {
            return SchedulerReply::error(err);
        }

        let kernel_res = ops
            .apply_policy(tid, profile.class, profile.nice)
            .and_then(|()| ops.apply_priority(tid, profile.nice))
            .and_then(|()| {
                if affinity_mask != 0 {
                    ops.apply_affinity(tid, affinity_mask)
                } else {
                    Ok(())
                }
            });
        if let Err(err) = kernel_res {
            if let Some(prev) = existing {
                let _ = ops.apply_policy(tid, prev.class, prev.nice);
                if !prev.class.is_realtime() {
                    let _ = ops.apply_priority(tid, prev.nice);
                }
            }
            self.stats.note_error(owner_pid, tid, err);
            return SchedulerReply::error(err);
        }

        // Thread is now non-RT in Ring 0; release any previously held RT admission.
        let _ = self.realtime.release(tid);

        let stored_affinity = if affinity_mask != 0 {
            affinity_mask
        } else {
            existing.map(|e| e.affinity_mask).unwrap_or(1)
        };
        match self.threads.register(RegisterParams {
            pid: owner_pid,
            tid,
            nice: profile.nice,
            class: profile.class,
            affinity_mask: stored_affinity,
            priority_weight: profile.priority_weight,
            flags,
            allow_supervisor: is_sup,
            enforce_pid_quota: !is_sup,
        }) {
            Ok(snapshot) => {
                self.stats.note_register(snapshot);
                SchedulerReply::ok(
                    snapshot.tid as u64,
                    snapshot.priority_weight as u64,
                    ((self.threads.active_count() as u64) << 32)
                        | (snapshot.affinity_mask & 0xffff_ffff),
                    snapshot.class.as_u32() | ((snapshot.flags & 0xff) << 8),
                )
            }
            Err(err) => SchedulerReply::error(err),
        }
    }

    fn handle_set_priority<O: SchedulerOps>(
        &mut self,
        ops: &mut O,
        sender_pid: u32,
        sender_class: u8,
        self_pid: u32,
        payload: &[u8],
    ) -> SchedulerReply {
        let tid = match read_u32(payload, 0) {
            Ok(0) => sender_pid,
            Ok(value) => value,
            Err(err) => return SchedulerReply::error(err),
        };
        let raw_nice = match read_i32(payload, 4) {
            Ok(value) => value,
            Err(err) => return SchedulerReply::error(err),
        };
        let latency_hint = match read_u32(payload, 8) {
            Ok(value) => value.min(u16::MAX as u32) as u16,
            Err(err) => return SchedulerReply::error(err),
        };

        let Some(existing) = self.threads.snapshot_any(tid) else {
            return SchedulerReply::error(syscall::ENOENT);
        };
        if !self.can_manage_target(ops, sender_pid, sender_class, self_pid, existing.pid, tid) {
            self.record_denied();
            return SchedulerReply::error(syscall::EPERM);
        }

        let rt_priv = is_rt_privileged(sender_pid, sender_class, existing.pid);
        let profile = self
            .advisor
            .recommend(raw_nice, latency_hint, existing.class);

        if existing.class == SchedulingClass::Deadline {
            return SchedulerReply::error(syscall::EINVAL);
        }
        if existing.class == SchedulingClass::Realtime && !rt_priv {
            self.record_denied();
            return SchedulerReply::error(syscall::EPERM);
        }
        if !rt_priv && (profile.nice < 0 || profile.nice < existing.nice) {
            self.record_denied();
            return SchedulerReply::error(syscall::EPERM);
        }

        let kernel_res = if existing.class == SchedulingClass::Realtime {
            ops.apply_policy(existing.tid, SchedulingClass::Realtime, profile.nice)
        } else {
            ops.apply_priority(existing.tid, profile.nice)
        };
        if let Err(err) = kernel_res {
            self.stats.note_error(existing.pid, existing.tid, err);
            return SchedulerReply::error(err);
        }

        match self
            .threads
            .update_priority_for(tid, profile.nice, profile.priority_weight)
        {
            Ok(snapshot) => {
                self.stats.note_priority(snapshot);
                SchedulerReply::ok(
                    snapshot.tid as u64,
                    snapshot.priority_weight as u64,
                    ((profile.quantum_ms as u64) << 32) | (snapshot.nice as i16 as u16 as u64),
                    profile.class.as_u32() | ((snapshot.flags & 0xff) << 8),
                )
            }
            Err(err) => SchedulerReply::error(err),
        }
    }

    fn handle_set_policy<O: SchedulerOps>(
        &mut self,
        ops: &mut O,
        sender_pid: u32,
        sender_class: u8,
        self_pid: u32,
        payload: &[u8],
    ) -> SchedulerReply {
        let tid = match read_u32(payload, 0) {
            Ok(0) => sender_pid,
            Ok(value) => value,
            Err(err) => return SchedulerReply::error(err),
        };
        let raw_class = match read_u32(payload, 4) {
            Ok(value) => value,
            Err(err) => return SchedulerReply::error(err),
        };
        let raw_nice = match read_i32(payload, 8) {
            Ok(value) => value,
            Err(err) => return SchedulerReply::error(err),
        };
        let runtime_us = match read_u32(payload, 12) {
            Ok(value) => value,
            Err(err) => return SchedulerReply::error(err),
        };
        let period_us = match read_u32(payload, 16) {
            Ok(value) => value,
            Err(err) => return SchedulerReply::error(err),
        };
        let flags = match read_u32(payload, 20) {
            Ok(value) => value,
            Err(err) => return SchedulerReply::error(err),
        };

        let Some(class) = SchedulingClass::from_u32(raw_class) else {
            return SchedulerReply::error(syscall::EINVAL);
        };
        let Some(existing) = self.threads.snapshot_any(tid) else {
            return SchedulerReply::error(syscall::ENOENT);
        };
        if !self.can_manage_target(ops, sender_pid, sender_class, self_pid, existing.pid, tid) {
            self.record_denied();
            return SchedulerReply::error(syscall::EPERM);
        }

        let profile = self.advisor.recommend(raw_nice, 4, class);
        let is_rt = class.is_realtime();
        let rt_priv = is_rt_privileged(sender_pid, sender_class, existing.pid);

        if is_rt && (!rt_priv || is_target_confined(ops.peer_restrictions(existing.pid))) {
            self.record_denied();
            return SchedulerReply::error(syscall::EPERM);
        }
        if !is_rt && !rt_priv && (profile.nice < 0 || profile.nice < existing.nice) {
            self.record_denied();
            return SchedulerReply::error(syscall::EPERM);
        }

        let previous_rt = self.realtime.snapshot(tid);
        if is_rt {
            if let Err(err) = self.realtime.admit(tid, runtime_us, period_us) {
                self.stats.note_error(existing.pid, tid, err);
                return SchedulerReply::error(err);
            }
        }

        let kernel_res = ops.apply_policy(tid, class, profile.nice).and_then(|()| {
            if is_rt {
                Ok(())
            } else {
                ops.apply_priority(tid, profile.nice)
            }
        });
        if let Err(err) = kernel_res {
            if is_rt {
                self.realtime.restore(tid, previous_rt);
            } else {
                let _ = ops.apply_policy(tid, existing.class, existing.nice);
                if !existing.class.is_realtime() {
                    let _ = ops.apply_priority(tid, existing.nice);
                }
            }
            self.stats.note_error(existing.pid, tid, err);
            return SchedulerReply::error(err);
        }

        if !is_rt {
            let _ = self.realtime.release(tid);
        }

        match self.threads.update_policy_for(
            tid,
            class,
            profile.nice,
            profile.priority_weight,
            flags,
        ) {
            Ok(snapshot) => {
                self.stats.note_policy(snapshot);
                let rt_total = self.realtime.total_utilization_ppm() as u64;
                SchedulerReply::ok(
                    snapshot.tid as u64,
                    snapshot.priority_weight as u64,
                    rt_total,
                    snapshot.class.as_u32(),
                )
            }
            Err(err) => {
                if is_rt {
                    self.realtime.restore(tid, previous_rt);
                }
                SchedulerReply::error(err)
            }
        }
    }

    fn handle_set_affinity<O: SchedulerOps>(
        &mut self,
        ops: &mut O,
        sender_pid: u32,
        sender_class: u8,
        self_pid: u32,
        payload: &[u8],
    ) -> SchedulerReply {
        let tid = match read_u32(payload, 0) {
            Ok(0) => sender_pid,
            Ok(value) => value,
            Err(err) => return SchedulerReply::error(err),
        };
        let affinity_mask = match read_u64(payload, 8) {
            Ok(0) => return SchedulerReply::error(syscall::EINVAL),
            Ok(value) => value,
            Err(err) => return SchedulerReply::error(err),
        };

        let Some(existing) = self.threads.snapshot_any(tid) else {
            return SchedulerReply::error(syscall::ENOENT);
        };
        if !self.can_manage_target(ops, sender_pid, sender_class, self_pid, existing.pid, tid) {
            self.record_denied();
            return SchedulerReply::error(syscall::EPERM);
        }

        if let Err(err) = ops.apply_affinity(tid, affinity_mask) {
            self.stats.note_error(existing.pid, tid, err);
            return SchedulerReply::error(err);
        }

        match self.threads.set_affinity_for(tid, affinity_mask) {
            Ok(snapshot) => {
                self.stats.note_affinity(snapshot);
                SchedulerReply::ok(
                    snapshot.tid as u64,
                    snapshot.affinity_mask,
                    self.stats.active_count() as u64,
                    snapshot.class.as_u32(),
                )
            }
            Err(err) => SchedulerReply::error(err),
        }
    }

    fn handle_yield(&mut self, sender_pid: u32, payload: &[u8]) -> SchedulerReply {
        let tid = match read_u32(payload, 0) {
            Ok(0) => sender_pid,
            Ok(value) => value,
            Err(err) => return SchedulerReply::error(err),
        };
        let owner_pid = match self.threads.owner_pid(tid) {
            Some(pid) if pid == sender_pid => pid,
            Some(_) => {
                self.record_denied();
                return SchedulerReply::error(syscall::EPERM);
            }
            None => return SchedulerReply::error(syscall::ENOENT),
        };

        self.stats.note_yield(owner_pid, tid);
        let yields = self
            .stats
            .snapshot(tid)
            .map(|stats| stats.yield_count)
            .unwrap_or(0);
        SchedulerReply::ok(tid as u64, yields as u64, 0, 0)
    }

    fn handle_get_stat(
        &mut self,
        sender_pid: u32,
        sender_class: u8,
        payload: &[u8],
    ) -> SchedulerReply {
        let tid = match read_u32(payload, 0) {
            Ok(0) => sender_pid,
            Ok(value) => value,
            Err(err) => return SchedulerReply::error(err),
        };
        let Some(thread) = self.threads.snapshot_any(tid) else {
            return SchedulerReply::error(syscall::ENOENT);
        };
        if thread.pid != sender_pid && !is_supervisor(sender_pid, sender_class) {
            self.record_denied();
            return SchedulerReply::error(syscall::EPERM);
        }

        let stats = match self.stats.snapshot(tid) {
            Some(stats) => stats,
            None => {
                self.stats.note_register(thread);
                match self.stats.snapshot(tid) {
                    Some(stats) => stats,
                    None => return SchedulerReply::error(syscall::ENOSPC),
                }
            }
        };
        let rt = self.realtime.snapshot(tid);
        SchedulerReply::ok(
            ((stats.pid as u64) << 32) | stats.tid as u64,
            ((stats.yield_count as u64) << 32) | (stats.priority_weight as u64),
            rt.map(|entry| ((entry.runtime_us as u64) << 32) | entry.period_us as u64)
                .unwrap_or(
                    ((stats.affinity_mask & 0xffff_ffff) << 32)
                        | ((stats.last_error as i32 as u32) as u64),
                ),
            stats.class.as_u32()
                | ((stats.priority_updates.min(0xff) as u32) << 8)
                | ((stats.policy_updates.min(0xff) as u32) << 16)
                | ((stats.affinity_updates.min(0xff) as u32) << 24),
        )
    }

    fn handle_realtime_admit<O: SchedulerOps>(
        &mut self,
        ops: &O,
        sender_pid: u32,
        sender_class: u8,
        self_pid: u32,
        payload: &[u8],
    ) -> SchedulerReply {
        let tid = match read_u32(payload, 0) {
            Ok(0) => sender_pid,
            Ok(value) => value,
            Err(err) => return SchedulerReply::error(err),
        };
        let runtime_us = match read_u32(payload, 4) {
            Ok(value) => value,
            Err(err) => return SchedulerReply::error(err),
        };
        let period_us = match read_u32(payload, 8) {
            Ok(value) => value,
            Err(err) => return SchedulerReply::error(err),
        };
        let Some(existing) = self.threads.snapshot_any(tid) else {
            return SchedulerReply::error(syscall::ENOENT);
        };
        if !self.can_manage_target(ops, sender_pid, sender_class, self_pid, existing.pid, tid)
            || !is_rt_privileged(sender_pid, sender_class, existing.pid)
            || is_target_confined(ops.peer_restrictions(existing.pid))
        {
            self.record_denied();
            return SchedulerReply::error(syscall::EPERM);
        }

        match self.realtime.admit(tid, runtime_us, period_us) {
            Ok(snapshot) => SchedulerReply::ok(
                snapshot.tid as u64,
                snapshot.utilization_ppm as u64,
                snapshot.total_utilization_ppm as u64,
                existing.pid,
            ),
            Err(err) => {
                self.stats.note_error(existing.pid, tid, err);
                SchedulerReply::error(err)
            }
        }
    }

    fn handle_realtime_release<O: SchedulerOps>(
        &mut self,
        ops: &mut O,
        sender_pid: u32,
        sender_class: u8,
        self_pid: u32,
        payload: &[u8],
    ) -> SchedulerReply {
        let tid = match read_u32(payload, 0) {
            Ok(0) => sender_pid,
            Ok(value) => value,
            Err(err) => return SchedulerReply::error(err),
        };
        let Some(existing) = self.threads.snapshot_any(tid) else {
            return SchedulerReply::error(syscall::ENOENT);
        };
        if !self.can_manage_target(ops, sender_pid, sender_class, self_pid, existing.pid, tid) {
            self.record_denied();
            return SchedulerReply::error(syscall::EPERM);
        }
        if self.realtime.snapshot(tid).is_none() {
            return SchedulerReply::error(syscall::ENOENT);
        }

        // Prevent RT accounting bypass: releasing an RT budget MUST demote an active RT thread
        // back to CFS in Ring 0 before freeing utilization_ppm.
        if existing.class.is_realtime() {
            let safe_nice = existing.nice.max(0);
            let is_sup = is_supervisor(sender_pid, sender_class);
            let demote_res = ops
                .apply_policy(tid, SchedulingClass::Cfs, safe_nice)
                .and_then(|()| ops.apply_priority(tid, safe_nice));
            if let Err(err) = demote_res {
                let dead_target = err == syscall::ESRCH || err == syscall::ENOENT;
                if !(is_sup && dead_target) {
                    self.stats.note_error(existing.pid, tid, err);
                    return SchedulerReply::error(err);
                }
            }
            let profile = self
                .advisor
                .recommend(safe_nice as i32, 8, SchedulingClass::Cfs);
            if let Ok(updated) = self.threads.update_policy_for(
                tid,
                SchedulingClass::Cfs,
                profile.nice,
                profile.priority_weight,
                existing.flags,
            ) {
                self.stats.note_policy(updated);
            }
        }

        match self.realtime.release(tid) {
            Some(snapshot) => SchedulerReply::ok(
                snapshot.tid as u64,
                snapshot.utilization_ppm as u64,
                snapshot.total_utilization_ppm as u64,
                existing.pid,
            ),
            None => SchedulerReply::error(syscall::ENOENT),
        }
    }

    fn handle_unregister<O: SchedulerOps>(
        &mut self,
        ops: &mut O,
        sender_pid: u32,
        sender_class: u8,
        self_pid: u32,
        payload: &[u8],
    ) -> SchedulerReply {
        let tid = match read_u32(payload, 0) {
            Ok(0) => sender_pid,
            Ok(value) => value,
            Err(err) => return SchedulerReply::error(err),
        };
        let Some(existing) = self.threads.snapshot_any(tid) else {
            return SchedulerReply::error(syscall::ENOENT);
        };
        if !self.can_manage_target(ops, sender_pid, sender_class, self_pid, existing.pid, tid) {
            self.record_denied();
            return SchedulerReply::error(syscall::EPERM);
        }

        if existing.class.is_realtime() {
            let safe_nice = existing.nice.max(0);
            let is_sup = is_supervisor(sender_pid, sender_class);
            let demote_res = ops
                .apply_policy(tid, SchedulingClass::Cfs, safe_nice)
                .and_then(|()| ops.apply_priority(tid, safe_nice));
            if let Err(err) = demote_res {
                let dead_target = err == syscall::ESRCH || err == syscall::ENOENT;
                if !(is_sup && dead_target) {
                    self.stats.note_error(existing.pid, tid, err);
                    return SchedulerReply::error(err);
                }
            }
        }

        let _ = self.realtime.release(tid);
        let _ = self.threads.unregister(tid);
        let _ = self.stats.remove(tid);

        SchedulerReply::ok(
            tid as u64,
            self.threads.active_count() as u64,
            self.realtime.total_utilization_ppm() as u64,
            existing.pid,
        )
    }

    fn handle_stats(&mut self, sender_pid: u32, sender_class: u8) -> SchedulerReply {
        if !is_supervisor(sender_pid, sender_class) {
            self.record_denied();
            return SchedulerReply::error(syscall::EPERM);
        }
        let snap = self.stats_snapshot();
        SchedulerReply::ok(
            snap.active_threads as u64,
            ((snap.rt_threads as u64) << 32) | (snap.total_utilization_ppm as u64),
            snap.stats_entries as u64,
            snap.denied_requests,
        )
    }
}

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
