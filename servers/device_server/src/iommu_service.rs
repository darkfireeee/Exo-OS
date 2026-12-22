//! Userspace IOMMU domain ownership and DMA fault ledger for `device_server`.

use exo_syscall_abi as syscall;

pub const MAX_DOMAINS: usize = 64;

#[derive(Clone, Copy)]
struct DomainRecord {
    active: bool,
    pid: u32,
    domain_hint: u32,
    device_count: u32,
    fault_count: u32,
    last_fault_code: u32,
    last_fault_value0: u64,
    last_fault_value1: u64,
}

impl DomainRecord {
    const fn empty() -> Self {
        Self {
            active: false,
            pid: 0,
            domain_hint: 0,
            device_count: 0,
            fault_count: 0,
            last_fault_code: 0,
            last_fault_value0: 0,
            last_fault_value1: 0,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DomainSnapshot {
    pub domain_hint: u32,
    pub device_count: u32,
    pub fault_count: u32,
    pub last_fault_code: u32,
    pub last_fault_value0: u64,
    pub last_fault_value1: u64,
}

pub struct IommuLedger {
    domains: [DomainRecord; MAX_DOMAINS],
    total_faults: u64,
}

impl IommuLedger {
    pub const fn new() -> Self {
        Self {
            domains: [DomainRecord::empty(); MAX_DOMAINS],
            total_faults: 0,
        }
    }

    /// Returns `true` if `pid` can be bound (already present or a free slot exists).
    pub fn can_bind_driver(&self, pid: u32) -> bool {
        if pid == 0 {
            return false;
        }
        self.domains
            .iter()
            .any(|entry| !entry.active || entry.pid == pid)
    }

    /// Binds a claimed device to `pid`'s IOMMU ledger slot, incrementing `device_count`
    /// when a driver claims multiple PCI functions without clobbering existing faults.
    pub fn bind_driver(&mut self, pid: u32, domain_hint: u32) -> Result<DomainSnapshot, i64> {
        if pid == 0 {
            return Err(syscall::EINVAL);
        }

        if let Some(idx) = self
            .domains
            .iter()
            .position(|entry| entry.active && entry.pid == pid)
        {
            self.domains[idx].device_count = self.domains[idx].device_count.saturating_add(1);
            return Ok(self.snapshot_at(idx));
        }

        let Some(idx) = self.domains.iter().position(|entry| !entry.active) else {
            return Err(syscall::ENOSPC);
        };

        self.domains[idx] = DomainRecord {
            active: true,
            pid,
            domain_hint,
            device_count: 1,
            fault_count: 0,
            last_fault_code: 0,
            last_fault_value0: 0,
            last_fault_value1: 0,
        };
        Ok(self.snapshot_at(idx))
    }

    /// Removes `pid`'s domain ledger entry (called when all of `pid`'s claims are released).
    pub fn unbind_driver(&mut self, pid: u32) -> bool {
        if pid == 0 {
            return false;
        }
        if let Some(idx) = self
            .domains
            .iter()
            .position(|entry| entry.active && entry.pid == pid)
        {
            self.domains[idx] = DomainRecord::empty();
            return true;
        }
        false
    }

    pub fn report_fault(
        &mut self,
        pid: u32,
        fault_code: u32,
        value0: u64,
        value1: u64,
    ) -> Result<DomainSnapshot, i64> {
        let Some(idx) = self
            .domains
            .iter()
            .position(|entry| entry.active && entry.pid == pid)
        else {
            return Err(syscall::ENOENT);
        };

        let entry = &mut self.domains[idx];
        entry.fault_count = entry.fault_count.saturating_add(1);
        entry.last_fault_code = fault_code;
        entry.last_fault_value0 = value0;
        entry.last_fault_value1 = value1;
        self.total_faults = self.total_faults.saturating_add(1);
        Ok(self.snapshot_at(idx))
    }

    pub fn snapshot(&self, pid: u32) -> Option<DomainSnapshot> {
        if pid == 0 {
            return None;
        }
        let idx = self
            .domains
            .iter()
            .position(|entry| entry.active && entry.pid == pid)?;
        Some(self.snapshot_at(idx))
    }

    pub fn active_count(&self) -> u32 {
        self.domains.iter().filter(|entry| entry.active).count() as u32
    }

    pub fn total_faults(&self) -> u64 {
        self.total_faults
    }

    fn snapshot_at(&self, idx: usize) -> DomainSnapshot {
        let entry = self.domains[idx];
        DomainSnapshot {
            domain_hint: entry.domain_hint,
            device_count: entry.device_count,
            fault_count: entry.fault_count,
            last_fault_code: entry.last_fault_code,
            last_fault_value0: entry.last_fault_value0,
            last_fault_value1: entry.last_fault_value1,
        }
    }
}

impl Default for IommuLedger {
    fn default() -> Self {
        Self::new()
    }
}
