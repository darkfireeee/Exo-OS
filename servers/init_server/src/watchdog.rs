//! 3-strike liveness watchdog for supervised Stratum 1/2 services.

use crate::Service;
use exo_syscall_abi as syscall;

pub const MAX_MISSED_POLLS: u8 = 3;

pub struct InitWatchdog<const N: usize> {
    missed_polls: [u8; N],
}

impl<const N: usize> InitWatchdog<N> {
    pub const fn new() -> Self {
        Self {
            missed_polls: [0; N],
        }
    }

    pub fn observe_spawn(&mut self, idx: usize) {
        if idx < N {
            self.missed_polls[idx] = 0;
        }
    }

    pub fn observe_stop(&mut self, idx: usize) {
        if idx < N {
            self.missed_polls[idx] = 0;
        }
    }

    pub fn missed_count(&self, idx: usize) -> u8 {
        if idx < N {
            self.missed_polls[idx]
        } else {
            0
        }
    }

    /// Evaluates liveness of `service` at slot `idx` using caller-provided `is_alive(pid)`.
    /// Returns `false` once `MAX_MISSED_POLLS` consecutive liveness probes fail.
    pub fn check_with<F>(&mut self, idx: usize, service: &Service, mut is_alive: F) -> bool
    where
        F: FnMut(u32) -> bool,
    {
        if idx >= N {
            return true;
        }

        let pid = service.current_pid();
        if pid == 0 {
            self.missed_polls[idx] = 0;
            return true;
        }

        if is_alive(pid) {
            self.missed_polls[idx] = 0;
            true
        } else {
            self.missed_polls[idx] = self.missed_polls[idx].saturating_add(1);
            self.missed_polls[idx] < MAX_MISSED_POLLS
        }
    }

    /// Bare-metal liveness probe via `SYS_KILL(pid, 0)`.
    pub fn check(&mut self, idx: usize, service: &Service) -> bool {
        self.check_with(idx, service, |pid| {
            // SAFETY: `SYS_KILL(pid, 0)` performs a read-only liveness check with no pointers.
            unsafe { syscall::syscall2(syscall::SYS_KILL, pid as u64, 0) == 0 }
        })
    }
}

impl<const N: usize> Default for InitWatchdog<N> {
    fn default() -> Self {
        Self::new()
    }
}
