// kernel/src/fs/exofs/gc/sweeper.rs
//
// ==============================================================================
// Sweep Phase for the Tricolor GC
// Ring 0 . no_std . Exo-OS
//
// This module implements the sweep phase of the tricolor GC:
//   After marking, blobs that remain WHITE are orphans.
//   The sweeper collects them and places them into the deferred delete queue.
//
// Compliance:
//   GC-01 : deferred deletion via BLOB_REFCOUNT (min 2 epochs)
//   GC-07 : never delete an EPOCH_PINNED blob
//   DEAD-01 : never acquire EPOCH_COMMIT_LOCK
//   RECUR-01 : iterative processing
//   ARITH-02 : checked_add / saturating_*
//   OOM-02 : try_reserve before push
//   DAG-01 : no imports from ipc/, process/, arch/
// ==============================================================================

use alloc::vec::Vec;
use core::fmt;

use crate::fs::exofs::core::{BlobId, EpochId, ExofsError, ExofsResult};
use crate::fs::exofs::epoch::epoch_pin::is_epoch_pinned;
use crate::fs::exofs::gc::blob_refcount::BLOB_REFCOUNT;
use crate::fs::exofs::gc::gc_metrics::GC_METRICS;
use crate::fs::exofs::gc::gc_state::GC_STATE;
use crate::fs::exofs::gc::tricolor::TricolorWorkspace;
use crate::scheduler::sync::spinlock::SpinLock;
use alloc::vec::Vec as AllocVec;

// ==============================================================================
// Constants
// ==============================================================================

/// Maximum number of blobs swept per pass.
pub const MAX_SWEEP_PER_PASS: usize = 131_072;

/// Sweep batch size (GC-05: non-blocking).
pub const SWEEP_BATCH_SIZE: usize = 512;

const IMMUTABLE_META_KEY: &[u8] = b"immutable";

fn immutable_value_enabled(value: &[u8]) -> bool {
    !value.is_empty() && value[0] != 0 && value != b"0" && value != b"false"
}

fn is_immutable_blob(blob_id: BlobId) -> ExofsResult<bool> {
    let mut value: AllocVec<u8> = AllocVec::new();
    match crate::fs::exofs::syscall::object_set_meta::meta_get(
        blob_id,
        IMMUTABLE_META_KEY,
        &mut value,
    ) {
        Ok(_) => Ok(immutable_value_enabled(&value)),
        Err(ExofsError::ObjectNotFound) | Err(ExofsError::BlobNotFound) => Ok(false),
        Err(err) => Err(err),
    }
}

// ==============================================================================
// SweeperResult — full result of the sweep phase
// ==============================================================================

/// Result of a sweep phase.
#[derive(Debug, Default, Clone)]
pub struct SweeperResult {
    /// White blobs found after marking.
    pub white_blobs_found: u64,
    /// Blobs actually sent to deferred deletion (GC-01).
    pub blobs_deferred: u64,
    /// Blobs skipped because EPOCH_PINNED (GC-07).
    pub pinned_skipped: u64,
    /// Blobs skipped because ref_count > 0 (still referenced).
    pub refcount_skipped: u64,
    /// Bytes freed (deferred deletion scheduled).
    pub bytes_deferred: u64,
    /// Queue-full errors.
    pub deferred_full_errs: u64,
    /// Sweep batches executed.
    pub batches_executed: u64,
    /// Phase complete (all white blobs processed).
    pub phase_complete: bool,
}

impl fmt::Display for SweeperResult {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "SweeperResult[white={} deferred={} pinned={} rcskip={} bytes={} errs={} batches={}]",
            self.white_blobs_found,
            self.blobs_deferred,
            self.pinned_skipped,
            self.refcount_skipped,
            self.bytes_deferred,
            self.deferred_full_errs,
            self.batches_executed,
        )
    }
}

// ==============================================================================
// SweepConfig — sweeper configuration
// ==============================================================================

/// Sweep phase configuration.
#[derive(Debug, Clone)]
pub struct SweepConfig {
    /// Size of a sweep batch.
    pub batch_size: usize,
    /// Maximum number of blobs per pass.
    pub max_per_pass: usize,
    /// Current epoch for the deferred delete queue.
    pub current_epoch: EpochId,
}

impl Default for SweepConfig {
    fn default() -> Self {
        Self {
            batch_size: SWEEP_BATCH_SIZE,
            max_per_pass: MAX_SWEEP_PER_PASS,
            current_epoch: EpochId(0),
        }
    }
}

// ==============================================================================
// SweeperInner — internal state
// ==============================================================================

struct SweeperInner {
    config: SweepConfig,
    total_result: SweeperResult,
    pass_count: u64,
}

// ==============================================================================
// Sweeper — thread-safe facade
// ==============================================================================

/// GC sweeper: collects white blobs after the marking phase.
pub struct Sweeper {
    inner: SpinLock<SweeperInner>,
}

impl Sweeper {
    pub const fn new() -> Self {
        Self {
            inner: SpinLock::new(SweeperInner {
                config: SweepConfig {
                    batch_size: SWEEP_BATCH_SIZE,
                    max_per_pass: MAX_SWEEP_PER_PASS,
                    current_epoch: EpochId(0),
                },
                total_result: SweeperResult {
                    white_blobs_found: 0,
                    blobs_deferred: 0,
                    pinned_skipped: 0,
                    refcount_skipped: 0,
                    bytes_deferred: 0,
                    deferred_full_errs: 0,
                    batches_executed: 0,
                    phase_complete: false,
                },
                pass_count: 0,
            }),
        }
    }

    // ── Configuration ───────────────────────────────────────────────────────

    pub fn set_config(&self, config: SweepConfig) {
        self.inner.lock().config = config;
    }

    pub fn get_config(&self) -> SweepConfig {
        self.inner.lock().config.clone()
    }

    pub fn set_epoch(&self, epoch: EpochId) {
        self.inner.lock().config.current_epoch = epoch;
    }

    // ── Main sweep phase ─────────────────────────────────────────────────────

    /// Runs the sweep phase on `workspace`.
    ///
    /// Extracts all remaining WHITE blobs after marking,
    /// and defers them for deletion via BLOB_REFCOUNT (GC-01).
    ///
    /// GC-07: EPOCH_PINNED blobs are skipped.
    /// GC-05: batch processing to avoid blocking.
    pub fn run_sweep_phase(&self, workspace: &mut TricolorWorkspace) -> ExofsResult<SweeperResult> {
        let (batch_size, max_per_pass, current_epoch) = {
            let g = self.inner.lock();
            (
                g.config.batch_size,
                g.config.max_per_pass,
                g.config.current_epoch,
            )
        };

        // Retrieve all white blobs from the workspace.
        // collect_white() returns Vec<(BlobId, phys_size)>.
        let white_pairs: Vec<(BlobId, u64)> = workspace.collect_white();
        // Extract only BlobIds for batch processing.
        let white_blobs: Vec<BlobId> = white_pairs.iter().map(|(b, _)| *b).collect();
        let total_white = white_blobs.len();

        let mut result = SweeperResult::default();
        result.white_blobs_found = total_white as u64;

        // Batch processing (RECUR-01, GC-05).
        let mut processed = 0usize;
        let mut batch_start = 0usize;

        while batch_start < total_white && processed < max_per_pass {
            let batch_end = (batch_start + batch_size).min(total_white);
            let batch = &white_blobs[batch_start..batch_end];

            let batch_r = self.sweep_batch(batch, current_epoch)?;
            result.blobs_deferred = result.blobs_deferred.saturating_add(batch_r.blobs_deferred);
            result.pinned_skipped = result.pinned_skipped.saturating_add(batch_r.pinned_skipped);
            result.refcount_skipped = result
                .refcount_skipped
                .saturating_add(batch_r.refcount_skipped);
            result.bytes_deferred = result.bytes_deferred.saturating_add(batch_r.bytes_deferred);
            result.deferred_full_errs = result
                .deferred_full_errs
                .saturating_add(batch_r.deferred_full_errs);
            result.batches_executed = result.batches_executed.saturating_add(1);

            processed = processed.saturating_add(batch.len());
            batch_start = batch_end;
        }

        if batch_start >= total_white || processed >= max_per_pass {
            result.phase_complete = batch_start >= total_white;
        } else {
            result.phase_complete = true;
        }

        // Update global metrics.
        GC_METRICS.add_blobs_collected(result.blobs_deferred);
        GC_METRICS.add_bytes_freed(result.bytes_deferred);
        GC_METRICS.add_deferred_flushed(result.blobs_deferred);
        GC_METRICS.add_pinned_skipped(result.pinned_skipped);

        // Record in GC state.
        GC_STATE.record_scanned(result.blobs_deferred);

        // Update internal stats.
        {
            let mut g = self.inner.lock();
            g.pass_count = g.pass_count.saturating_add(1);
            let t = &mut g.total_result;
            t.white_blobs_found = t.white_blobs_found.saturating_add(result.white_blobs_found);
            t.blobs_deferred = t.blobs_deferred.saturating_add(result.blobs_deferred);
            t.pinned_skipped = t.pinned_skipped.saturating_add(result.pinned_skipped);
            t.refcount_skipped = t.refcount_skipped.saturating_add(result.refcount_skipped);
            t.bytes_deferred = t.bytes_deferred.saturating_add(result.bytes_deferred);
            t.deferred_full_errs = t
                .deferred_full_errs
                .saturating_add(result.deferred_full_errs);
            t.batches_executed = t.batches_executed.saturating_add(result.batches_executed);
        }

        Ok(result)
    }

    /// Processes a batch of white blobs.
    fn sweep_batch(
        &self,
        batch: &[BlobId],
        current_epoch: EpochId,
    ) -> ExofsResult<BatchSweepResult> {
        let mut br = BatchSweepResult::default();

        for &blob_id in batch {
            // Retrieve blob creation epoch from BLOB_REFCOUNT.
            let (create_epoch, phys_size) = BLOB_REFCOUNT.get_epoch_and_size(&blob_id);

            // GC-07: do not delete if epoch is pinned.
            if is_epoch_pinned(create_epoch) {
                br.pinned_skipped = br.pinned_skipped.saturating_add(1);
                continue;
            }
            if is_immutable_blob(blob_id)? {
                br.pinned_skipped = br.pinned_skipped.saturating_add(1);
                continue;
            }

            // Verify ref_count before decrementing (safety).
            let rc = BLOB_REFCOUNT.get_count(&blob_id);
            if rc > 0 {
                // Still referenced — do not delete.
                br.refcount_skipped = br.refcount_skipped.saturating_add(1);
                continue;
            }

            // Blob is already at zero: add to the deferred queue without
            // underflowing the counter.
            match BLOB_REFCOUNT.queue_zero(&blob_id, current_epoch) {
                Ok(_) => {
                    br.blobs_deferred = br.blobs_deferred.saturating_add(1);
                    br.bytes_deferred = br.bytes_deferred.saturating_add(phys_size);
                }
                Err(ExofsError::Resource) => {
                    // Deferred delete queue is full.
                    br.deferred_full_errs = br.deferred_full_errs.saturating_add(1);
                }
                Err(_) => {
                    br.deferred_full_errs = br.deferred_full_errs.saturating_add(1);
                }
            }
        }

        Ok(br)
    }

    // ── Deferred queue lifetime ──────────────────────────────────────────────

    /// Flushes the deferred delete queue for eligible blobs.
    ///
    /// GC-01: only blobs with `min_epoch <= current_epoch` are freed.
    pub fn flush_deferred(&self, current_epoch: EpochId) -> ExofsResult<u64> {
        let deferred_entries = BLOB_REFCOUNT.flush_deferred(current_epoch);
        let mut bytes_freed: u64 = 0;
        let mut blobs_removed: u64 = 0;
        for entry in &deferred_entries {
            if let Ok(bytes) = BLOB_REFCOUNT.remove_zero(&entry.blob_id) {
                bytes_freed = bytes_freed.saturating_add(bytes);
                blobs_removed = blobs_removed.saturating_add(1);
            }
        }
        let flushed = deferred_entries.len() as u64;
        GC_METRICS.add_deferred_flushed(flushed);
        if bytes_freed > 0 {
            GC_METRICS.add_bytes_freed(bytes_freed);
        }
        if blobs_removed > 0 {
            GC_METRICS.add_blobs_collected(blobs_removed);
        }
        Ok(flushed)
    }

    // ── Accessors ───────────────────────────────────────────────────────────

    /// Cumulative stats.
    pub fn total_result(&self) -> SweeperResult {
        self.inner.lock().total_result.clone()
    }

    /// Number of passes.
    pub fn pass_count(&self) -> u64 {
        self.inner.lock().pass_count
    }

    /// Reset stats.
    pub fn reset_stats(&self) {
        let mut g = self.inner.lock();
        g.total_result = SweeperResult::default();
        g.pass_count = 0;
    }
}

// ==============================================================================
// BatchSweepResult — internal
// ==============================================================================

#[derive(Default)]
struct BatchSweepResult {
    blobs_deferred: u64,
    pinned_skipped: u64,
    refcount_skipped: u64,
    bytes_deferred: u64,
    deferred_full_errs: u64,
}

// ==============================================================================
// Global instance
// ==============================================================================

/// Global GC sweeper.
pub static SWEEPER: Sweeper = Sweeper::new();

// ==============================================================================
// Tests
// ==============================================================================

#[cfg(test)]
use crate::fs::exofs::test_support::TestUnwrapExt;
#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::exofs::core::BlobId;
    use crate::fs::exofs::gc::tricolor::{BlobNode, TricolorWorkspace};

    fn bid(b: u8) -> BlobId {
        let mut a = [0u8; 32];
        a[0] = b;
        BlobId(a)
    }

    fn white_node(b: u8) -> BlobNode {
        // ref_count = 0, unpinned, epoch = 0
        BlobNode::new(bid(b), 512, 0, 0, 0, false)
    }

    #[test]
    fn test_sweep_empty_workspace() {
        let sweeper = Sweeper::new();
        let mut ws = TricolorWorkspace::new().test_unwrap();
        let result = sweeper.run_sweep_phase(&mut ws).test_unwrap();
        assert_eq!(result.white_blobs_found, 0);
        assert!(result.phase_complete);
    }

    #[test]
    fn test_sweep_finds_white_blobs() {
        let sweeper = Sweeper::new();
        let mut ws = TricolorWorkspace::new().test_unwrap();
        // Insert 3 white nodes (neither greyed nor blackened).
        ws.insert_node(white_node(1));
        ws.insert_node(white_node(2));
        ws.insert_node(white_node(3));
        // All are white.
        let result = sweeper.run_sweep_phase(&mut ws).test_unwrap();
        assert_eq!(result.white_blobs_found, 3);
    }

    #[test]
    fn test_sweep_black_nodes_not_sweeped() {
        let sweeper = Sweeper::new();
        let mut ws = TricolorWorkspace::new().test_unwrap();
        // Node grey -> black (marked live)
        ws.insert_node(white_node(1));
        ws.grey(bid(1)).test_unwrap();
        ws.blacken(&bid(1));
        // White node
        ws.insert_node(white_node(2));
        let result = sweeper.run_sweep_phase(&mut ws).test_unwrap();
        // Only the white node is found.
        assert_eq!(result.white_blobs_found, 1);
    }

    #[test]
    fn test_sweep_config() {
        let sweeper = Sweeper::new();
        sweeper.set_config(SweepConfig {
            batch_size: 16,
            max_per_pass: 100,
            current_epoch: EpochId(5),
        });
        let cfg = sweeper.get_config();
        assert_eq!(cfg.batch_size, 16);
        assert_eq!(cfg.current_epoch, EpochId(5));
    }
}
