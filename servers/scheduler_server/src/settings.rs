//! Priority, policy, processors.

use exo_syscall_abi as syscall;
use super::policy_advisor::SchedulingClass;
use super::protocol::{read_i32, read_u32, read_u64, SchedulerReply};
use super::ops::{SchedulerOps, is_rt_privileged, is_target_confined};
use super::service::SchedulerService;

impl SchedulerService {

    pub(super) fn handle_set_priority<O: SchedulerOps>(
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

    pub(super) fn handle_set_policy<O: SchedulerOps>(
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

    pub(super) fn handle_set_affinity<O: SchedulerOps>(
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
}
