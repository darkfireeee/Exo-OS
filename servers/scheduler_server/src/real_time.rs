//! Threads with a time that must be kept.

use exo_syscall_abi as syscall;
use super::policy_advisor::SchedulingClass;
use super::protocol::{read_u32, SchedulerReply};
use super::ops::{SchedulerOps, is_rt_privileged, is_supervisor, is_target_confined};
use super::service::SchedulerService;

impl SchedulerService {

    pub(super) fn handle_realtime_admit<O: SchedulerOps>(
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

    pub(super) fn handle_realtime_release<O: SchedulerOps>(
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
}
