//! The threads that are followed, and what is asked for each.

use exo_syscall_abi as syscall;
use super::policy_advisor::{PolicyAdvisor, SchedulingClass};
use super::protocol::{read_i32, read_u32, read_u64, SchedulerReply};
use super::realtime_admit::RealtimeAdmission;
use super::stats_collector::StatsCollector;
use super::thread_table::{RegisterParams, ThreadTable};
use super::ops::{
    SchedulerOps, is_init_authority, is_protected_pid, is_rt_privileged, is_supervisor,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SchedulerStatsSnapshot {
    pub active_threads: u32,
    pub rt_threads: u32,
    pub total_utilization_ppm: u32,
    pub stats_entries: u32,
    pub denied_requests: u32,
}

pub struct SchedulerService {
    pub(super) advisor: PolicyAdvisor,
    pub(super) threads: ThreadTable,
    pub(super) realtime: RealtimeAdmission,
    pub(super) stats: StatsCollector,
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
    pub(super) fn can_manage_target<O: SchedulerOps>(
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

    pub(super) fn handle_register<O: SchedulerOps>(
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

    pub(super) fn handle_yield(&mut self, sender_pid: u32, payload: &[u8]) -> SchedulerReply {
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

    pub(super) fn handle_get_stat(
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

    pub(super) fn handle_unregister<O: SchedulerOps>(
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

    pub(super) fn handle_stats(&mut self, sender_pid: u32, sender_class: u8) -> SchedulerReply {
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
