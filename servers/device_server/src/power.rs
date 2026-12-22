//! Bounded driver power state and restart-backoff table for `device_server`.

use exo_syscall_abi as syscall;

pub const MAX_POWER_POLICIES: usize = 64;
pub const INITIAL_BACKOFF_MS: u64 = 100;
pub const MAX_BACKOFF_MS: u64 = 60_000;

#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PowerState {
    Active = 0,
    Suspended = 1,
    Quiesced = 2,
    RestartPending = 3,
}

impl PowerState {
    pub fn from_u32(value: u32) -> Option<Self> {
        match value {
            0 => Some(Self::Active),
            1 => Some(Self::Suspended),
            2 => Some(Self::Quiesced),
            3 => Some(Self::RestartPending),
            _ => None,
        }
    }
}

#[derive(Clone, Copy)]
struct PowerPolicy {
    active: bool,
    pid: u32,
    state: PowerState,
    restart_backoff_ms: u64,
    last_signal: u32,
    release_seq: u64,
}

impl PowerPolicy {
    const fn empty() -> Self {
        Self {
            active: false,
            pid: 0,
            state: PowerState::Active,
            restart_backoff_ms: 0,
            last_signal: 0,
            release_seq: 0,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PowerSnapshot {
    pub state: PowerState,
    pub restart_backoff_ms: u64,
    pub last_signal: u32,
}

pub struct PowerPolicyTable {
    entries: [PowerPolicy; MAX_POWER_POLICIES],
    next_release_seq: u64,
}

impl PowerPolicyTable {
    pub const fn new() -> Self {
        Self {
            entries: [PowerPolicy::empty(); MAX_POWER_POLICIES],
            next_release_seq: 1,
        }
    }

    pub fn is_tracked(&self, pid: u32) -> bool {
        pid != 0
            && self
                .entries
                .iter()
                .any(|entry| entry.active && entry.pid == pid)
    }

    /// Returns `true` if `pid` already has a slot or a free slot is available.
    pub fn can_track(&self, pid: u32) -> bool {
        if pid == 0 {
            return false;
        }
        self.entries
            .iter()
            .any(|entry| !entry.active || entry.pid == pid)
    }

    /// Reclaims the oldest `RestartPending` tombstone that owns no live devices,
    /// preventing long-uptime driver restarts from exhausting the 64-slot table
    /// while never evicting any active, suspended, quiesced, or device-owning PID.
    pub fn reclaim_oldest_released<F>(&mut self, mut owns_device: F) -> bool
    where
        F: FnMut(u32) -> bool,
    {
        let mut victim: Option<(usize, u64)> = None;
        for (idx, entry) in self.entries.iter().enumerate() {
            if entry.active
                && entry.state == PowerState::RestartPending
                && !owns_device(entry.pid)
            {
                let replace = match victim {
                    None => true,
                    Some((_, best_seq)) => entry.release_seq < best_seq,
                };
                if replace {
                    victim = Some((idx, entry.release_seq));
                }
            }
        }
        if let Some((idx, _)) = victim {
            self.entries[idx] = PowerPolicy::empty();
            true
        } else {
            false
        }
    }

    fn slot_mut(&mut self, pid: u32) -> Result<&mut PowerPolicy, i64> {
        if pid == 0 {
            return Err(syscall::EINVAL);
        }
        if let Some(idx) = self
            .entries
            .iter()
            .position(|entry| entry.active && entry.pid == pid)
        {
            return Ok(&mut self.entries[idx]);
        }

        let Some(idx) = self.entries.iter().position(|entry| !entry.active) else {
            return Err(syscall::ENOSPC);
        };
        self.entries[idx] = PowerPolicy {
            active: true,
            pid,
            state: PowerState::Active,
            restart_backoff_ms: 0,
            last_signal: 0,
            release_seq: 0,
        };
        Ok(&mut self.entries[idx])
    }

    pub fn set_state(&mut self, pid: u32, state: PowerState) -> Result<PowerSnapshot, i64> {
        let seq = if state == PowerState::RestartPending {
            let s = self.next_release_seq;
            self.next_release_seq = self.next_release_seq.saturating_add(1);
            s
        } else {
            0
        };
        let slot = self.slot_mut(pid)?;
        slot.state = state;
        match state {
            PowerState::RestartPending => {
                slot.restart_backoff_ms = slot
                    .restart_backoff_ms
                    .saturating_mul(2)
                    .max(INITIAL_BACKOFF_MS)
                    .min(MAX_BACKOFF_MS);
                slot.release_seq = seq;
            }
            PowerState::Active => {
                slot.restart_backoff_ms = 0;
                slot.release_seq = 0;
            }
            PowerState::Suspended | PowerState::Quiesced => {
                slot.release_seq = 0;
            }
        }
        Ok(PowerSnapshot {
            state: slot.state,
            restart_backoff_ms: slot.restart_backoff_ms,
            last_signal: slot.last_signal,
        })
    }

    pub fn note_release(&mut self, pid: u32, signal: u32) -> Result<PowerSnapshot, i64> {
        let seq = self.next_release_seq;
        self.next_release_seq = self.next_release_seq.saturating_add(1);
        let slot = self.slot_mut(pid)?;
        slot.last_signal = signal;
        slot.state = PowerState::RestartPending;
        slot.restart_backoff_ms = slot
            .restart_backoff_ms
            .saturating_mul(2)
            .max(INITIAL_BACKOFF_MS)
            .min(MAX_BACKOFF_MS);
        slot.release_seq = seq;
        Ok(PowerSnapshot {
            state: slot.state,
            restart_backoff_ms: slot.restart_backoff_ms,
            last_signal: slot.last_signal,
        })
    }

    pub fn snapshot(&self, pid: u32) -> Option<PowerSnapshot> {
        if pid == 0 {
            return None;
        }
        let entry = self
            .entries
            .iter()
            .find(|entry| entry.active && entry.pid == pid)?;
        Some(PowerSnapshot {
            state: entry.state,
            restart_backoff_ms: entry.restart_backoff_ms,
            last_signal: entry.last_signal,
        })
    }

    pub fn remove_pid(&mut self, pid: u32) -> bool {
        if pid == 0 {
            return false;
        }
        if let Some(idx) = self
            .entries
            .iter()
            .position(|entry| entry.active && entry.pid == pid)
        {
            self.entries[idx] = PowerPolicy::empty();
            return true;
        }
        false
    }
}

impl Default for PowerPolicyTable {
    fn default() -> Self {
        Self::new()
    }
}
