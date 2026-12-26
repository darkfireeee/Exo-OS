// kernel/src/process/resource/cgroup.rs
//
// ═══════════════════════════════════════════════════════════════════════════════
// cgroups v2 (basic) — Exo-OS Layer 1.5
// ═══════════════════════════════════════════════════════════════════════════════

use crate::scheduler::sync::spinlock::SpinLock;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

/// Maximum number of cgroups.
const MAX_CGROUPS: usize = 256;

/// CPU policies for a cgroup.
#[derive(Copy, Clone, Debug)]
#[repr(C)]
pub struct CpuPolicy {
    /// CPU quota in µs per period (0 = unlimited).
    pub quota_us: u64,
    /// Quota period (µs).
    pub period_us: u64,
    /// Relative weight (1..10000 similar to CFS).
    pub weight: u32,
}

impl CpuPolicy {
    const DEFAULT: Self = Self {
        quota_us: 0,
        period_us: 100_000,
        weight: 100,
    };
}

/// Memory policies for a cgroup.
#[derive(Copy, Clone, Debug)]
#[repr(C)]
pub struct MemPolicy {
    /// Memory limit (bytes, 0 = unlimited).
    pub limit_bytes: u64,
    /// Swap limit (bytes).
    pub swap_bytes: u64,
}

impl MemPolicy {
    const DEFAULT: Self = Self {
        limit_bytes: 0,
        swap_bytes: 0,
    };
}

/// PID policies for a cgroup.
#[derive(Copy, Clone, Debug)]
#[repr(C)]
pub struct PidPolicy {
    /// Maximum number of processes (0 = unlimited).
    pub max: u32,
}

impl PidPolicy {
    const DEFAULT: Self = Self { max: 0 };
}

/// A cgroup (hierarchy node).
#[repr(C)]
pub struct Cgroup {
    /// Unique identifier (index in table).
    pub id: u32,
    /// Parent cgroup ID (0 = root).
    pub parent_id: u32,
    /// Number of member processes.
    pub pop: AtomicU32,
    /// Reference counter.
    pub refcount: AtomicU32,
    /// Validity.
    pub valid: AtomicU32,
    /// Configuration lock.
    pub lock: SpinLock<()>,
    /// CPU policy.
    pub cpu: CpuPolicy,
    /// Memory policy.
    pub mem: MemPolicy,
    /// PID policy.
    pub pids: PidPolicy,
    // Usage counters
    pub cpu_time_us: AtomicU64,
    pub mem_usage: AtomicU64,
    pub pid_count: AtomicU32,
}

impl Cgroup {
    const fn empty() -> Self {
        Self {
            id: 0,
            parent_id: 0,
            pop: AtomicU32::new(0),
            refcount: AtomicU32::new(0),
            valid: AtomicU32::new(0),
            lock: SpinLock::new(()),
            cpu: CpuPolicy::DEFAULT,
            mem: MemPolicy::DEFAULT,
            pids: PidPolicy::DEFAULT,
            cpu_time_us: AtomicU64::new(0),
            mem_usage: AtomicU64::new(0),
            pid_count: AtomicU32::new(0),
        }
    }
}

unsafe impl Sync for Cgroup {}

/// Global cgroup table.
pub struct CgroupTable {
    slots: [Cgroup; MAX_CGROUPS],
    lock: SpinLock<()>,
    count: AtomicU32,
}

unsafe impl Sync for CgroupTable {}

impl Default for CgroupTable {
    fn default() -> Self {
        Self::new()
    }
}

impl CgroupTable {
    const fn new() -> Self {
        Self {
            slots: [const { Cgroup::empty() }; MAX_CGROUPS],
            lock: SpinLock::new(()),
            count: AtomicU32::new(0),
        }
    }
}

/// Global table.
static CGROUP_TABLE: CgroupTable = CgroupTable::new();
static CGROUP_INITIALIZED: AtomicBool = AtomicBool::new(false);

/// Initializes root cgroup.
///
/// Idempotent: boot calls this before `scheduler::init()` so runqueues
/// can never observe a missing root cgroup, then `process::init()` calls it
/// again during full process initialization.
/// Non-atomic fields (id, parent_id) are already 0 by static construction.
pub fn init() {
    if CGROUP_INITIALIZED.swap(true, Ordering::AcqRel) {
        return;
    }
    let root = &CGROUP_TABLE.slots[0];
    root.refcount.store(1, Ordering::Release);
    root.valid.store(1, Ordering::Release);
    CGROUP_TABLE.count.store(1, Ordering::Release);
}
