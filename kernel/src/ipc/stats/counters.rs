// ipc/stats/counters.rs — What `exo_perf_read` shows about messages.
//
// RULE STATS-01: all counters are AtomicU64 — never a mutex.

use core::sync::atomic::{AtomicU64, Ordering};

/// What is counted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(usize)]
pub enum StatEvent {
    MessageSent,
    MessageReceived,
    /// A send that found the mailbox full.
    MessageDropped,
    /// A call of the kernel or of a server to a server.
    RpcCall,
    /// One whose time ran out.
    RpcTimeout,
}

const STAT_COUNT: usize = StatEvent::RpcTimeout as usize + 1;

pub struct IpcStats {
    counters: [AtomicU64; STAT_COUNT],
}

impl IpcStats {
    pub const fn new() -> Self {
        Self { counters: [const { AtomicU64::new(0) }; STAT_COUNT] }
    }

    #[inline(always)]
    pub fn record(&self, event: StatEvent) {
        self.counters[event as usize].fetch_add(1, Ordering::Relaxed);
    }

    /// A copy of the current values.
    pub fn snapshot(&self) -> IpcStatsSnapshot {
        IpcStatsSnapshot { values: core::array::from_fn(|i| self.counters[i].load(Ordering::Relaxed)) }
    }
}

pub static IPC_STATS: IpcStats = IpcStats::new();

/// The counters at one moment.
#[derive(Debug, Clone)]
pub struct IpcStatsSnapshot {
    values: [u64; STAT_COUNT],
}

impl IpcStatsSnapshot {
    fn get(&self, event: StatEvent) -> u64 {
        self.values[event as usize]
    }

    pub fn messages_sent(&self) -> u64 {
        self.get(StatEvent::MessageSent)
    }

    pub fn messages_received(&self) -> u64 {
        self.get(StatEvent::MessageReceived)
    }

    pub fn messages_dropped(&self) -> u64 {
        self.get(StatEvent::MessageDropped)
    }

    pub fn rpc_calls(&self) -> u64 {
        self.get(StatEvent::RpcCall)
    }

    pub fn rpc_timeouts(&self) -> u64 {
        self.get(StatEvent::RpcTimeout)
    }
}
