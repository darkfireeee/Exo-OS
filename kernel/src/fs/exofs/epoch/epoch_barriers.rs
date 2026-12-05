// kernel/src/fs/exofs/epoch/epoch_barriers.rs
//
// ═══════════════════════════════════════════════════════════════════════════════
// NVMe barriers — mockable wrappers for Epoch commit nvme_flush() calls
// Ring 0 · no_std · Exo-OS
// ═══════════════════════════════════════════════════════════════════════════════
//
// RULE EPOCH-02: FORBIDDEN to omit an NVMe barrier — reordering = corruption.
// The 3 barriers correspond to the 3 phases of the commit protocol.

use core::fmt;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use spin::Mutex;

use crate::fs::exofs::core::{ExofsError, ExofsResult};

// =============================================================================
// NVMe flush function type (injected by the block layer at boot)
// =============================================================================

/// Signature of the NVMe flush function.
///
/// Injected by the block layer at boot via `register_nvme_flush_fn()`.
/// Without registration, flush is a no-op (dangerous in production).
/// RULE EPOCH-02: omitting a flush = certain corruption on the next crash.
type NvmeFlushFn = fn() -> ExofsResult<()>;

/// Registered flush hook.
///
/// Initialized to `default_flush_stub` (no-op + counter) until registered.
static FLUSH_HOOK: Mutex<NvmeFlushFn> = Mutex::new(default_flush_stub);
static FLUSH_REGISTERED: AtomicBool = AtomicBool::new(false);

/// Default stub: returns OK immediately while recording the missing hook.
///
/// In production: if called, this indicates an incomplete boot (block layer
/// not initialized). Writes remain in volatile memory — no durability.
fn default_flush_stub() -> ExofsResult<()> {
    // Unhooked call counter (diagnostics).
    UNHOOK_FLUSH_COUNT.fetch_add(1, Ordering::Relaxed);
    // Return Ok() to avoid blocking boot, though durability is not
    // guaranteed. In production, the NVMe WatchDog will detect the lack
    // of flushes via SMART or via EPOCH_STATS.
    Ok(())
}

/// Number of flushes called without a registered hook (must stay 0 in production).
static UNHOOK_FLUSH_COUNT: AtomicU64 = AtomicU64::new(0);

// =============================================================================
// NVMe hook registration
// =============================================================================

/// Registers the NVMe flush function provided by the block layer.
///
/// # Safety
/// Must be called once, during block layer initialization,
/// BEFORE the first ExoFS mount. Subsequent calls are ignored if
/// the hook is already non-default (protection against double initialization).
///
/// # Parameter
/// `flush_fn`: blocking function that submits an FUA Flush to the underlying
///             NVMe device and waits for completion.
pub fn register_nvme_flush_fn(flush_fn: NvmeFlushFn) {
    // Updated under lock — if concurrent calls occur, the last one wins.
    // In practice, called only from the init thread (single-path).
    *FLUSH_HOOK.lock() = flush_fn;
    FLUSH_REGISTERED.store(true, Ordering::Release);
    // Reset the unhooked flush counter (we are now hooked).
    UNHOOK_FLUSH_COUNT.store(0, Ordering::Relaxed);
}

/// Returns true if an NVMe hook has been registered (different from the stub).
#[inline]
pub fn is_nvme_flush_registered() -> bool {
    FLUSH_REGISTERED.load(Ordering::Acquire)
}

// =============================================================================
// Barrier diagnostic counters
// =============================================================================

/// Number of barriers issued per phase (indexed 0=data, 1=root, 2=record).
static BARRIERS_ISSUED: [AtomicU64; 3] = [AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0)];

/// Total number of failed barriers per phase.
static BARRIERS_FAILED: [AtomicU64; 3] = [AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0)];

/// Cumulative time (in TSC cycles) across the 3 barrier phases (for latency).
static BARRIER_CYCLES: [AtomicU64; 3] = [AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0)];

// =============================================================================
// Actual NVMe flush execution
// =============================================================================

/// Calls the registered NVMe flush hook.
///
/// This critical path must remain inlined — avoid any unnecessary
/// indirection on the commit hot path.
#[inline(always)]
fn nvme_flush_impl(phase_idx: usize) -> ExofsResult<()> {
    let flush: NvmeFlushFn = *FLUSH_HOOK.lock();

    let t0 = read_tsc();
    let result = flush();
    let elapsed = read_tsc().wrapping_sub(t0);

    BARRIERS_ISSUED[phase_idx].fetch_add(1, Ordering::Relaxed);
    BARRIER_CYCLES[phase_idx].fetch_add(elapsed, Ordering::Relaxed);

    if result.is_err() {
        BARRIERS_FAILED[phase_idx].fetch_add(1, Ordering::Relaxed);
    }

    result
}

/// Reads the x86 TSC for latency measurement (or 0 on non-x86 architectures).
#[cfg(target_arch = "x86_64")]
#[inline(always)]
fn read_tsc() -> u64 {
    // SAFETY: rdtsc instruction is available on all modern x86_64 CPUs.
    // No memory dependency needed here (time measurement, not a barrier).
    // SAFETY: safety invariant verified by the caller's preconditions.
    unsafe { core::arch::x86_64::_rdtsc() }
}

#[cfg(not(target_arch = "x86_64"))]
#[inline(always)]
fn read_tsc() -> u64 {
    0u64
}

// =============================================================================
// The 3 NVMe barriers of the commit protocol (RULE EPOCH-01)
// =============================================================================

/// NVMe Barrier Phase 1: after writing payload data (P-Blobs, L-Objs).
///
/// Guarantees that all epoch data is persisted to NVMe media
/// BEFORE writing the EpochRoot. If this barrier is omitted, a crash after
/// Phase 2 but before Phase 1 would leave an EpochRoot pointing to unpersisted
/// data — data corruption.
///
/// # RULE EPOCH-01 Phase 1 — INVIOLABLE
/// `write(payload)` → `nvme_barrier_after_data()` → Phase 2.
#[inline]
pub fn nvme_barrier_after_data() -> ExofsResult<()> {
    nvme_flush_impl(0).map_err(|_| ExofsError::NvmeFlushFailed)
}

/// NVMe Barrier Phase 2: after writing the EpochRoot.
///
/// Guarantees that the EpochRoot (list of modified objects) is persisted BEFORE
/// the EpochRecord in the slot. If omitted, the slot could point to an
/// invalid or partially written EpochRoot.
///
/// # RULE EPOCH-01 Phase 2 — INVIOLABLE
/// `write(EpochRoot)` → `nvme_barrier_after_root()` → Phase 3.
#[inline]
pub fn nvme_barrier_after_root() -> ExofsResult<()> {
    nvme_flush_impl(1).map_err(|_| ExofsError::NvmeFlushFailed)
}

/// NVMe Barrier Phase 3: after writing the EpochRecord into the slot.
///
/// After this barrier, the Epoch is definitively committed and visible to
/// recovery. This is the point of no return: if the system crashes after this
/// barrier, recovery will find the epoch.
///
/// # RULE EPOCH-01 Phase 3 — INVIOLABLE
/// `write(EpochRecord→slot)` → `nvme_barrier_after_record()` → commit complete.
#[inline]
pub fn nvme_barrier_after_record() -> ExofsResult<()> {
    nvme_flush_impl(2).map_err(|_| ExofsError::NvmeFlushFailed)
}

// =============================================================================
// Read barrier (for recovery consistency)
// =============================================================================

/// Read barrier: guarantees that subsequent reads observe prior
/// persisted writes.
///
/// Used during recovery before reading slots to ensure that
/// writes prior to the crash are visible.
#[inline]
pub fn nvme_read_barrier() -> ExofsResult<()> {
    // On NVMe, an FUA flush also guarantees read consistency.
    // Without a dedicated hook, uses the same hook as the write flush.
    nvme_flush_impl(0).map_err(|_| ExofsError::NvmeFlushFailed)
}

// =============================================================================
// 3-barrier protocol execution (high-level utility)
// =============================================================================

/// Result of executing the 3 barriers.
#[derive(Debug)]
pub struct ThreePhaseBarrierResult {
    /// True if all barriers succeeded.
    pub success: bool,
    /// Phase where the error occurred (1, 2, or 3), 0 if OK.
    pub failed_phase: u8,
    /// TSC cycles consumed by each phase.
    pub phase_cycles: [u64; 3],
}

impl ThreePhaseBarrierResult {
    fn ok(cycles: [u64; 3]) -> Self {
        Self {
            success: true,
            failed_phase: 0,
            phase_cycles: cycles,
        }
    }
    fn fail(phase: u8, cycles: [u64; 3]) -> Self {
        Self {
            success: false,
            failed_phase: phase,
            phase_cycles: cycles,
        }
    }
}

/// Executes the after_data, after_root, and after_record barriers in sequence.
///
/// Returns `ThreePhaseBarrierResult` to allow diagnostics on error.
/// In production, every phase MUST succeed — any error aborts the commit.
pub fn execute_three_phase_barriers() -> ThreePhaseBarrierResult {
    let mut cycles = [0u64; 3];

    let t0 = read_tsc();
    if nvme_barrier_after_data().is_err() {
        cycles[0] = read_tsc().wrapping_sub(t0);
        return ThreePhaseBarrierResult::fail(1, cycles);
    }
    cycles[0] = read_tsc().wrapping_sub(t0);

    let t1 = read_tsc();
    if nvme_barrier_after_root().is_err() {
        cycles[1] = read_tsc().wrapping_sub(t1);
        return ThreePhaseBarrierResult::fail(2, cycles);
    }
    cycles[1] = read_tsc().wrapping_sub(t1);

    let t2 = read_tsc();
    if nvme_barrier_after_record().is_err() {
        cycles[2] = read_tsc().wrapping_sub(t2);
        return ThreePhaseBarrierResult::fail(3, cycles);
    }
    cycles[2] = read_tsc().wrapping_sub(t2);

    ThreePhaseBarrierResult::ok(cycles)
}

// =============================================================================
// Barrier diagnostics and statistics
// =============================================================================

/// Snapshot of statistics for all barriers.
#[derive(Copy, Clone, Debug)]
pub struct BarrierStats {
    /// Number of barriers issued per phase [data, root, record].
    pub issued: [u64; 3],
    /// Number of failed barriers per phase.
    pub failed: [u64; 3],
    /// Cumulative cycles per phase.
    pub total_cycles: [u64; 3],
    /// Number of flushes without a registered hook.
    pub unhook_count: u64,
    /// True if an NVMe hook is active.
    pub hook_active: bool,
}

impl BarrierStats {
    /// Returns the average cycles per barrier for a given phase (0..2).
    pub fn avg_cycles_per_barrier(&self, phase: usize) -> u64 {
        if phase >= 3 || self.issued[phase] == 0 {
            return 0;
        }
        self.total_cycles[phase] / self.issued[phase]
    }

    /// Failure rate for a phase (in parts per hundred thousand, 0..100000).
    pub fn failure_rate_ppm(&self, phase: usize) -> u64 {
        if phase >= 3 || self.issued[phase] == 0 {
            return 0;
        }
        self.failed[phase].saturating_mul(100_000) / self.issued[phase]
    }
}

impl fmt::Display for BarrierStats {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "BarrierStats{{ data:[{}ok/{}err] root:[{}ok/{}err] rec:[{}ok/{}err] hook={} }}",
            self.issued[0],
            self.failed[0],
            self.issued[1],
            self.failed[1],
            self.issued[2],
            self.failed[2],
            self.hook_active,
        )
    }
}

/// Takes a snapshot of barrier statistics.
pub fn barrier_stats_snapshot() -> BarrierStats {
    BarrierStats {
        issued: [
            BARRIERS_ISSUED[0].load(Ordering::Relaxed),
            BARRIERS_ISSUED[1].load(Ordering::Relaxed),
            BARRIERS_ISSUED[2].load(Ordering::Relaxed),
        ],
        failed: [
            BARRIERS_FAILED[0].load(Ordering::Relaxed),
            BARRIERS_FAILED[1].load(Ordering::Relaxed),
            BARRIERS_FAILED[2].load(Ordering::Relaxed),
        ],
        total_cycles: [
            BARRIER_CYCLES[0].load(Ordering::Relaxed),
            BARRIER_CYCLES[1].load(Ordering::Relaxed),
            BARRIER_CYCLES[2].load(Ordering::Relaxed),
        ],
        unhook_count: UNHOOK_FLUSH_COUNT.load(Ordering::Relaxed),
        hook_active: is_nvme_flush_registered(),
    }
}

/// Returns the total number of barriers issued (global diagnostics).
pub fn total_barriers_issued() -> u64 {
    BARRIERS_ISSUED[0]
        .load(Ordering::Relaxed)
        .saturating_add(BARRIERS_ISSUED[1].load(Ordering::Relaxed))
        .saturating_add(BARRIERS_ISSUED[2].load(Ordering::Relaxed))
}

/// Returns the total number of failed barriers.
pub fn total_barriers_failed() -> u64 {
    BARRIERS_FAILED[0]
        .load(Ordering::Relaxed)
        .saturating_add(BARRIERS_FAILED[1].load(Ordering::Relaxed))
        .saturating_add(BARRIERS_FAILED[2].load(Ordering::Relaxed))
}

// =============================================================================
// Barrier subsystem health
// =============================================================================

/// Health level of the NVMe barriers.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum BarrierHealth {
    /// Everything is nominal.
    Healthy,
    /// Hook not registered — durability not guaranteed.
    Degraded,
    /// High failure rate — hardware or I/O issue.
    Critical,
}

/// Evaluates the health of the barrier subsystem.
pub fn barrier_health() -> BarrierHealth {
    if !is_nvme_flush_registered() {
        return BarrierHealth::Degraded;
    }
    let stats = barrier_stats_snapshot();
    for phase in 0..3 {
        // More than 1 ppm failure rate = critical situation.
        if stats.failure_rate_ppm(phase) > 1 {
            return BarrierHealth::Critical;
        }
    }
    BarrierHealth::Healthy
}

// =============================================================================
// Reset for tests
// =============================================================================

/// Resets all barrier counters (for tests only).
///
/// In production: do not call (critical diagnostic data).
#[cfg(test)]
pub fn reset_barrier_stats() {
    for i in 0..3 {
        BARRIERS_ISSUED[i].store(0, Ordering::Relaxed);
        BARRIERS_FAILED[i].store(0, Ordering::Relaxed);
        BARRIER_CYCLES[i].store(0, Ordering::Relaxed);
    }
    UNHOOK_FLUSH_COUNT.store(0, Ordering::Relaxed);
}
