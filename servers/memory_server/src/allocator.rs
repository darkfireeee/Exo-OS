use exo_syscall_abi as syscall;

/// Maximum number of PIDs simultaneously tracked in the quota table.
pub const MAX_QUOTA_ENTRIES: usize = 64;

/// Bounded default per-PID memory quota (256 MiB).
/// `init_server` (PID 1) may adjust individual PID limits via `MEMORY_MSG_QUOTA_SET`.
pub const DEFAULT_LIMIT_BYTES: u64 = 256 * 1024 * 1024;

#[derive(Clone, Copy)]
struct QuotaEntry {
    active: bool,
    pid: u32,
    used_bytes: u64,
    peak_bytes: u64,
    limit_bytes: u64,
}

impl QuotaEntry {
    const fn empty() -> Self {
        Self {
            active: false,
            pid: 0,
            used_bytes: 0,
            peak_bytes: 0,
            limit_bytes: DEFAULT_LIMIT_BYTES,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct QuotaSnapshot {
    pub used_bytes: u64,
    pub peak_bytes: u64,
    pub limit_bytes: u64,
}

pub struct QuotaTable {
    entries: [QuotaEntry; MAX_QUOTA_ENTRIES],
}

impl QuotaTable {
    pub const fn new() -> Self {
        Self {
            entries: [QuotaEntry::empty(); MAX_QUOTA_ENTRIES],
        }
    }

    fn find_index(&self, pid: u32) -> Option<usize> {
        if pid == 0 {
            return None;
        }
        self.entries
            .iter()
            .position(|entry| entry.active && entry.pid == pid)
    }

    fn entry_mut(&mut self, pid: u32) -> Result<&mut QuotaEntry, i64> {
        if pid == 0 {
            return Err(syscall::EINVAL);
        }
        if let Some(idx) = self.find_index(pid) {
            return Ok(&mut self.entries[idx]);
        }

        let Some(idx) = self.entries.iter().position(|entry| !entry.active) else {
            return Err(syscall::ENOSPC);
        };

        self.entries[idx] = QuotaEntry {
            active: true,
            pid,
            used_bytes: 0,
            peak_bytes: 0,
            limit_bytes: DEFAULT_LIMIT_BYTES,
        };
        Ok(&mut self.entries[idx])
    }

    pub fn reserve(&mut self, pid: u32, bytes: u64) -> Result<QuotaSnapshot, i64> {
        if pid == 0 {
            return Err(syscall::EINVAL);
        }
        let entry = self.entry_mut(pid)?;
        let next = entry.used_bytes.checked_add(bytes).ok_or(syscall::ENOMEM)?;
        if next > entry.limit_bytes {
            return Err(syscall::ENOMEM);
        }

        entry.used_bytes = next;
        if next > entry.peak_bytes {
            entry.peak_bytes = next;
        }

        Ok(QuotaSnapshot {
            used_bytes: entry.used_bytes,
            peak_bytes: entry.peak_bytes,
            limit_bytes: entry.limit_bytes,
        })
    }

    pub fn release(&mut self, pid: u32, bytes: u64) -> Result<QuotaSnapshot, i64> {
        if pid == 0 {
            return Err(syscall::EINVAL);
        }
        let Some(idx) = self.find_index(pid) else {
            return Err(syscall::ENOENT);
        };
        let entry = &mut self.entries[idx];
        entry.used_bytes = entry.used_bytes.saturating_sub(bytes);
        let snapshot = QuotaSnapshot {
            used_bytes: entry.used_bytes,
            peak_bytes: entry.peak_bytes,
            limit_bytes: entry.limit_bytes,
        };
        if entry.used_bytes == 0 && entry.limit_bytes == DEFAULT_LIMIT_BYTES {
            *entry = QuotaEntry::empty();
        }
        Ok(snapshot)
    }

    pub fn set_limit(&mut self, pid: u32, limit_bytes: u64) -> Result<QuotaSnapshot, i64> {
        if pid == 0 {
            return Err(syscall::EINVAL);
        }
        if let Some(idx) = self.find_index(pid) {
            let entry = &mut self.entries[idx];
            if limit_bytes < entry.used_bytes {
                return Err(syscall::EBUSY);
            }
            entry.limit_bytes = limit_bytes;
            let snapshot = QuotaSnapshot {
                used_bytes: entry.used_bytes,
                peak_bytes: entry.peak_bytes,
                limit_bytes: entry.limit_bytes,
            };
            // Reclaim idle slot when resetting an unused PID back to the default limit.
            if entry.used_bytes == 0 && entry.limit_bytes == DEFAULT_LIMIT_BYTES {
                *entry = QuotaEntry::empty();
            }
            return Ok(snapshot);
        }

        if limit_bytes == DEFAULT_LIMIT_BYTES {
            return Ok(QuotaSnapshot {
                used_bytes: 0,
                peak_bytes: 0,
                limit_bytes: DEFAULT_LIMIT_BYTES,
            });
        }

        let entry = self.entry_mut(pid)?;
        entry.limit_bytes = limit_bytes;
        Ok(QuotaSnapshot {
            used_bytes: entry.used_bytes,
            peak_bytes: entry.peak_bytes,
            limit_bytes: entry.limit_bytes,
        })
    }

    /// Removes a quota slot for an exited PID once all its regions have been freed.
    /// Returns `true` if a slot was reclaimed.
    pub fn remove_pid(&mut self, pid: u32) -> bool {
        let Some(idx) = self.find_index(pid) else {
            return false;
        };
        if self.entries[idx].used_bytes != 0 {
            return false;
        }
        self.entries[idx] = QuotaEntry::empty();
        true
    }

    pub fn snapshot(&self, pid: u32) -> Result<QuotaSnapshot, i64> {
        if pid == 0 {
            return Err(syscall::EINVAL);
        }
        if let Some(idx) = self.find_index(pid) {
            let entry = &self.entries[idx];
            return Ok(QuotaSnapshot {
                used_bytes: entry.used_bytes,
                peak_bytes: entry.peak_bytes,
                limit_bytes: entry.limit_bytes,
            });
        }
        Ok(QuotaSnapshot {
            used_bytes: 0,
            peak_bytes: 0,
            limit_bytes: DEFAULT_LIMIT_BYTES,
        })
    }

    pub fn active_entries(&self) -> usize {
        self.entries.iter().filter(|entry| entry.active).count()
    }

    pub fn total_used_bytes(&self) -> u64 {
        self.entries
            .iter()
            .filter(|entry| entry.active)
            .fold(0u64, |acc, entry| acc.saturating_add(entry.used_bytes))
    }
}

impl Default for QuotaTable {
    fn default() -> Self {
        Self::new()
    }
}
