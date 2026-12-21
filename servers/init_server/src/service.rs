//! Pure Stratum 1 supervised service state machine with exponential restart backoff.

use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

pub const SERVICE_STABLE_MS: u64 = 5_000;
pub const MAX_BACKOFF_TICKS: u32 = 32;

#[cfg(target_os = "none")]
fn default_now_ms() -> u64 {
    #[repr(C)]
    #[derive(Default)]
    struct Timespec {
        tv_sec: i64,
        tv_nsec: i64,
    }
    const CLOCK_MONOTONIC: u64 = 1;
    let mut ts = Timespec::default();
    // SAFETY: `ts` is a valid stack-allocated `Timespec` writable by `SYS_CLOCK_GETTIME`.
    let rc = unsafe {
        exo_syscall_abi::syscall2(
            exo_syscall_abi::SYS_CLOCK_GETTIME,
            CLOCK_MONOTONIC,
            &mut ts as *mut Timespec as u64,
        )
    };
    if rc != 0 || ts.tv_sec < 0 || ts.tv_nsec < 0 {
        return 0;
    }
    (ts.tv_sec as u64)
        .saturating_mul(1_000)
        .saturating_add((ts.tv_nsec as u64) / 1_000_000)
}

#[cfg(not(target_os = "none"))]
fn default_now_ms() -> u64 {
    0
}

/// Descriptor of a service supervised by `init_server` (PID 1).
pub struct Service {
    pub name: &'static str,
    pub bin_path: &'static [u8],
    pub pid: AtomicU32,
    /// Current exponential backoff ceiling (`1, 2, 4, 8, 16, 32`).
    /// Preserved across countdown ticks so consecutive rapid crashes genuinely escalate.
    pub restart_delay_ticks: AtomicU32,
    /// Remaining supervision ticks before the next restart attempt (`0` = ready now).
    pub restart_countdown: AtomicU32,
    pub spawn_time_ms: AtomicU64,
    pub disabled: AtomicBool,
    pub dead: AtomicBool,
    pub ready: AtomicBool,
}

impl Service {
    pub const fn new(name: &'static str, bin: &'static [u8]) -> Self {
        Self {
            name,
            bin_path: bin,
            pid: AtomicU32::new(0),
            restart_delay_ticks: AtomicU32::new(1),
            restart_countdown: AtomicU32::new(0),
            spawn_time_ms: AtomicU64::new(0),
            disabled: AtomicBool::new(false),
            dead: AtomicBool::new(false),
            ready: AtomicBool::new(false),
        }
    }

    pub fn current_pid(&self) -> u32 {
        self.pid.load(Ordering::Acquire)
    }

    pub fn delay(&self) -> u32 {
        self.restart_delay_ticks.load(Ordering::Acquire)
    }

    pub fn countdown(&self) -> u32 {
        self.restart_countdown.load(Ordering::Acquire)
    }

    pub fn is_disabled(&self) -> bool {
        self.disabled.load(Ordering::Acquire)
    }

    pub fn is_dead(&self) -> bool {
        self.dead.load(Ordering::Acquire)
    }

    pub fn is_ready(&self) -> bool {
        self.ready.load(Ordering::Acquire)
    }

    pub fn set_pid_at(&self, pid: u32, now_ms: u64) {
        self.pid.store(pid, Ordering::Release);
        self.disabled.store(false, Ordering::Release);
        self.dead.store(false, Ordering::Release);
        self.ready.store(false, Ordering::Release);
        self.restart_countdown.store(0, Ordering::Release);
        self.spawn_time_ms.store(now_ms, Ordering::Release);
    }

    pub fn set_pid(&self, pid: u32) {
        self.set_pid_at(pid, default_now_ms());
    }

    pub fn mark_ready(&self) {
        if self.current_pid() != 0 {
            self.ready.store(true, Ordering::Release);
        }
    }

    pub fn enable(&self) {
        self.disabled.store(false, Ordering::Release);
        self.dead.store(false, Ordering::Release);
    }

    pub fn disable(&self) {
        self.disabled.store(true, Ordering::Release);
        self.dead.store(true, Ordering::Release);
        self.ready.store(false, Ordering::Release);
        self.pid.store(0, Ordering::Release);
        self.spawn_time_ms.store(0, Ordering::Release);
        self.restart_delay_ticks.store(1, Ordering::Release);
        self.restart_countdown.store(0, Ordering::Release);
    }

    /// Clears backoff state so a service can be relaunched immediately
    /// (used by ExoPhoenix cold respawn and Stratum 2 async reconvergence).
    pub fn clear_restart_backoff(&self) {
        self.restart_delay_ticks.store(0, Ordering::Release);
        self.restart_countdown.store(0, Ordering::Release);
    }

    pub fn mark_dead_at(&self, now_ms: u64) {
        let spawn = self.spawn_time_ms.load(Ordering::Acquire);
        self.pid.store(0, Ordering::Release);
        self.dead.store(true, Ordering::Release);
        self.ready.store(false, Ordering::Release);
        self.spawn_time_ms.store(0, Ordering::Release);
        let next_delay = if spawn != 0 && now_ms.saturating_sub(spawn) >= SERVICE_STABLE_MS {
            1
        } else {
            let d = self.restart_delay_ticks.load(Ordering::Acquire).max(1);
            d.saturating_mul(2).min(MAX_BACKOFF_TICKS)
        };
        self.restart_delay_ticks
            .store(next_delay, Ordering::Release);
        self.restart_countdown.store(next_delay, Ordering::Release);
    }

    pub fn mark_dead(&self) {
        self.mark_dead_at(default_now_ms());
    }

    /// Advances the restart backoff countdown by one supervision tick.
    ///
    /// Returns `true` when the service is eligible for restart now, without mutating
    /// `restart_delay_ticks` so repeated rapid crashes continue escalating up to `32`.
    pub fn tick_restart_ready(&self) -> bool {
        let rem = self.restart_countdown.load(Ordering::Acquire);
        if rem <= 1 {
            self.restart_countdown.store(0, Ordering::Release);
            true
        } else {
            self.restart_countdown.store(rem - 1, Ordering::Release);
            false
        }
    }

    pub fn note_alive_at(&self, now_ms: u64) {
        let pid = self.current_pid();
        if pid == 0 {
            return;
        }
        let spawn = self.spawn_time_ms.load(Ordering::Acquire);
        if spawn != 0 && now_ms.saturating_sub(spawn) >= SERVICE_STABLE_MS {
            self.restart_delay_ticks.store(1, Ordering::Release);
            self.restart_countdown.store(0, Ordering::Release);
        }
    }

    pub fn note_alive(&self) {
        self.note_alive_at(default_now_ms());
    }
}
