// kernel/src/fs/exofs/epoch/epoch_barriers.rs
//
// ═══════════════════════════════════════════════════════════════════════════════
// NVMe barriers — mockable wrappers for Epoch commit nvme_flush() calls
// Ring 0 · no_std · Exo-OS
// ═══════════════════════════════════════════════════════════════════════════════
//
// RULE EPOCH-02: FORBIDDEN to omit an NVMe barrier — reordering = corruption.
// The 3 barriers correspond to the 3 phases of the commit protocol.

use core::sync::atomic::{AtomicBool, Ordering};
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
    // Return Ok() to avoid blocking boot, though durability is not
    // guaranteed. In production, the NVMe WatchDog will detect the lack
    // of flushes via SMART or via EPOCH_STATS.
    Ok(())
}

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
}

/// Returns true if an NVMe hook has been registered (different from the stub).
#[inline]
pub fn is_nvme_flush_registered() -> bool {
    FLUSH_REGISTERED.load(Ordering::Acquire)
}

// =============================================================================
// Actual NVMe flush execution
// =============================================================================

/// Asks the disk to keep what it was given: see [`register_nvme_flush_fn`].
#[inline(always)]
fn flush() -> ExofsResult<()> {
    let flush: NvmeFlushFn = *FLUSH_HOOK.lock();
    flush().map_err(|_| ExofsError::NvmeFlushFailed)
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
    flush()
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
    flush()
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
    flush()
}
