use exo_syscall_abi as syscall;

use crate::policy_advisor::SchedulingClass;

pub const MAX_THREADS: usize = 128;
pub const MAX_THREADS_PER_PID: usize = 8;

#[derive(Clone, Copy)]
struct ThreadRecord {
    active: bool,
    pid: u32,
    tid: u32,
    nice: i8,
    priority_weight: u32,
    class: SchedulingClass,
    affinity_mask: u64,
    flags: u32,
}

impl ThreadRecord {
    const fn empty() -> Self {
        Self {
            active: false,
            pid: 0,
            tid: 0,
            nice: 0,
            priority_weight: 1024,
            class: SchedulingClass::Cfs,
            affinity_mask: 1,
            flags: 0,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ThreadSnapshot {
    pub pid: u32,
    pub tid: u32,
    pub nice: i8,
    pub priority_weight: u32,
    pub class: SchedulingClass,
    pub affinity_mask: u64,
    pub flags: u32,
}

pub struct ThreadTable {
    records: [ThreadRecord; MAX_THREADS],
}

impl Default for ThreadTable {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Clone, Copy, Debug)]
pub struct RegisterParams {
    pub pid: u32,
    pub tid: u32,
    pub nice: i8,
    pub class: SchedulingClass,
    pub affinity_mask: u64,
    pub priority_weight: u32,
    pub flags: u32,
    pub allow_supervisor: bool,
    pub enforce_pid_quota: bool,
}

impl ThreadTable {
    pub const fn new() -> Self {
        Self {
            records: [ThreadRecord::empty(); MAX_THREADS],
        }
    }

    /// Pre-checks whether `register` can succeed without mutating state so Ring 0 syscalls
    /// are never executed for requests that would fail ownership or capacity checks.
    pub fn can_register(
        &self,
        pid: u32,
        tid: u32,
        allow_supervisor: bool,
        enforce_pid_quota: bool,
    ) -> Result<(), i64> {
        if pid == 0 || tid == 0 {
            return Err(syscall::EINVAL);
        }
        if let Some(idx) = self
            .records
            .iter()
            .position(|record| record.active && record.tid == tid)
        {
            if self.records[idx].pid != pid && !allow_supervisor {
                return Err(syscall::EPERM);
            }
            return Ok(());
        }
        if enforce_pid_quota && self.pid_thread_count(pid) >= MAX_THREADS_PER_PID {
            return Err(syscall::ENOSPC);
        }
        if self.records.iter().any(|record| !record.active) {
            Ok(())
        } else {
            Err(syscall::ENOSPC)
        }
    }

    pub fn register(&mut self, params: RegisterParams) -> Result<ThreadSnapshot, i64> {
        self.can_register(
            params.pid,
            params.tid,
            params.allow_supervisor,
            params.enforce_pid_quota,
        )?;
        let effective_mask = if params.affinity_mask == 0 {
            1
        } else {
            params.affinity_mask
        };

        if let Some(idx) = self
            .records
            .iter()
            .position(|record| record.active && record.tid == params.tid)
        {
            self.records[idx] = ThreadRecord {
                active: true,
                pid: self.records[idx].pid,
                tid: params.tid,
                nice: params.nice,
                priority_weight: params.priority_weight,
                class: params.class,
                affinity_mask: effective_mask,
                flags: params.flags,
            };
            return Ok(self.snapshot(idx));
        }

        let Some(idx) = self.records.iter().position(|record| !record.active) else {
            return Err(syscall::ENOSPC);
        };

        self.records[idx] = ThreadRecord {
            active: true,
            pid: params.pid,
            tid: params.tid,
            nice: params.nice,
            priority_weight: params.priority_weight,
            class: params.class,
            affinity_mask: effective_mask,
            flags: params.flags,
        };
        Ok(self.snapshot(idx))
    }

    pub fn update_priority_for(
        &mut self,
        tid: u32,
        nice: i8,
        priority_weight: u32,
    ) -> Result<ThreadSnapshot, i64> {
        let idx = self.lookup_any(tid)?;
        self.records[idx].nice = nice;
        self.records[idx].priority_weight = priority_weight;
        Ok(self.snapshot(idx))
    }

    pub fn update_policy_for(
        &mut self,
        tid: u32,
        class: SchedulingClass,
        nice: i8,
        priority_weight: u32,
        flags: u32,
    ) -> Result<ThreadSnapshot, i64> {
        let idx = self.lookup_any(tid)?;
        self.records[idx].class = class;
        self.records[idx].nice = nice;
        self.records[idx].priority_weight = priority_weight;
        self.records[idx].flags = flags;
        Ok(self.snapshot(idx))
    }

    pub fn set_affinity_for(
        &mut self,
        tid: u32,
        affinity_mask: u64,
    ) -> Result<ThreadSnapshot, i64> {
        if affinity_mask == 0 {
            return Err(syscall::EINVAL);
        }
        let idx = self.lookup_any(tid)?;
        self.records[idx].affinity_mask = affinity_mask;
        Ok(self.snapshot(idx))
    }

    pub fn unregister(&mut self, tid: u32) -> Option<ThreadSnapshot> {
        let idx = self
            .records
            .iter()
            .position(|record| record.active && record.tid == tid)?;
        let snap = self.snapshot(idx);
        self.records[idx] = ThreadRecord::empty();
        Some(snap)
    }

    pub fn snapshot_any(&self, tid: u32) -> Option<ThreadSnapshot> {
        let idx = self
            .records
            .iter()
            .position(|record| record.active && record.tid == tid)?;
        Some(self.snapshot(idx))
    }

    pub fn owner_pid(&self, tid: u32) -> Option<u32> {
        self.records
            .iter()
            .find(|record| record.active && record.tid == tid)
            .map(|record| record.pid)
    }

    pub fn pid_thread_count(&self, pid: u32) -> usize {
        self.records
            .iter()
            .filter(|record| record.active && record.pid == pid)
            .count()
    }

    pub fn active_count(&self) -> u32 {
        self.records.iter().filter(|record| record.active).count() as u32
    }

    fn lookup_any(&self, tid: u32) -> Result<usize, i64> {
        self.records
            .iter()
            .position(|record| record.active && record.tid == tid)
            .ok_or(syscall::ENOENT)
    }

    fn snapshot(&self, idx: usize) -> ThreadSnapshot {
        let record = self.records[idx];
        ThreadSnapshot {
            pid: record.pid,
            tid: record.tid,
            nice: record.nice,
            priority_weight: record.priority_weight,
            class: record.class,
            affinity_mask: record.affinity_mask,
            flags: record.flags,
        }
    }
}
