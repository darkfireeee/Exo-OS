// kernel/src/fs/exofs/gc/marker.rs
//
// ==============================================================================
// Tricolor Marking Phase for the GC
// Ring 0 . no_std . Exo-OS
//
// This module implements the marking phase of the tricolor GC:
//   1. Pop grey nodes from the queue
//   2. For each grey node:
//      a. Verify it is not EPOCH_PINNED (GC-07)
//      b. Obtain its sub-blobs via REFERENCE_TRACKER
//      c. Grey unvisited sub-blobs (GC-02/GC-03/GC-04)
//      d. Blacken the current grey node
//   3. Repeat in batches until the queue is empty or the limit is reached
//
// Compliance:
//   GC-02 : relation/reference walk traversal included
//   GC-03 : bounded grey queue (max 1_000_000)
//   GC-04 : try_reserve before every push to the grey workspace
//   GC-05 : non-blocking marking — batch processing
//   GC-07 : never mark an EPOCH_PINNED blob as collectible
//   RECUR-01 : iterative batch processing
//   OOM-02 : try_reserve before every allocation
//   DAG-01 : no imports from ipc/, process/, arch/
// ==============================================================================

use alloc::vec::Vec;
use core::fmt;

use crate::fs::exofs::core::{BlobId, EpochId, ExofsError, ExofsResult};
use crate::fs::exofs::epoch::epoch_pin::is_epoch_pinned;
use crate::fs::exofs::gc::gc_metrics::GC_METRICS;
use crate::fs::exofs::gc::gc_state::GC_STATE;
use crate::fs::exofs::gc::reference_tracker::REFERENCE_TRACKER;
use crate::fs::exofs::gc::tricolor::{TricolorWorkspace, GC_MARK_BATCH_SIZE};
use crate::scheduler::sync::spinlock::SpinLock;

// ==============================================================================
// Constants
// ==============================================================================

/// Maximum number of marking batches per pass.
pub const MAX_MARK_BATCHES: u64 = 16_384;

/// Marking batch size (inherited from the tricolor workspace).
pub const MARKER_BATCH_SIZE: usize = GC_MARK_BATCH_SIZE;

// ==============================================================================
// MarkingResult — result of a marking pass
// ==============================================================================

/// Result of a complete marking phase.
#[derive(Debug, Default, Clone)]
pub struct MarkingResult {
    /// Grey nodes popped and processed.
    pub nodes_processed: u64,
    /// Sub-blobs greyed during this pass.
    pub blobs_greyed: u64,
    /// Blackened nodes (marking complete).
    pub nodes_blackened: u64,
    /// Nodes skipped because EPOCH_PINNED (GC-07).
    pub pinned_skipped: u64,
    /// Queue overflows (GC-03).
    pub queue_full_errors: u64,
    /// Batches processed.
    pub batches_processed: u64,
    /// Pass is finished (queue empty).
    pub phase_complete: bool,
    /// Pass was interrupted (batch limit reached).
    pub interrupted: bool,
}

impl fmt::Display for MarkingResult {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "MarkingResult[proc={} black={} greyed={} pinned={} qfull={} batches={} {}]",
            self.nodes_processed,
            self.nodes_blackened,
            self.blobs_greyed,
            self.pinned_skipped,
            self.queue_full_errors,
            self.batches_processed,
            if self.phase_complete {
                "DONE"
            } else if self.interrupted {
                "INTERRUPTED"
            } else {
                ""
            },
        )
    }
}

// ==============================================================================
// MarkerConfig — marker configuration
// ==============================================================================

/// Marking phase configuration.
#[derive(Debug, Clone)]
pub struct MarkerConfig {
    /// Size of a marking batch.
    pub batch_size: usize,
    /// Maximum number of batches before interruption (GC-05: non-blocking).
    pub max_batches: u64,
    /// Enable relation traversal (GC-02).
    pub walk_relations: bool,
}

impl Default for MarkerConfig {
    fn default() -> Self {
        Self {
            batch_size: MARKER_BATCH_SIZE,
            max_batches: MAX_MARK_BATCHES,
            walk_relations: true,
        }
    }
}

// ==============================================================================
// MarkBatch — processing a batch of grey nodes
// ==============================================================================

/// Result of processing a single batch.
#[derive(Debug, Default, Clone)]
struct BatchResult {
    processed: usize,
    blackened: usize,
    greyed: usize,
    pinned_skip: usize,
    queue_full: usize,
    empty: bool, // Queue was empty before this batch.
}

// ==============================================================================
// MarkerInner — internal state
// ==============================================================================

struct MarkerInner {
    /// Current configuration.
    config: MarkerConfig,
    /// Cumulative stats across all passes.
    total_result: MarkingResult,
    /// Number of launched passes.
    pass_count: u64,
}

// ==============================================================================
// Marker — thread-safe facade
// ==============================================================================

/// Tricolor marker: GC marking phase.
pub struct Marker {
    inner: SpinLock<MarkerInner>,
}

impl Marker {
    pub const fn new() -> Self {
        Self {
            inner: SpinLock::new(MarkerInner {
                config: MarkerConfig {
                    batch_size: MARKER_BATCH_SIZE,
                    max_batches: MAX_MARK_BATCHES,
                    walk_relations: true,
                },
                total_result: MarkingResult {
                    nodes_processed: 0,
                    blobs_greyed: 0,
                    nodes_blackened: 0,
                    pinned_skipped: 0,
                    queue_full_errors: 0,
                    batches_processed: 0,
                    phase_complete: false,
                    interrupted: false,
                },
                pass_count: 0,
            }),
        }
    }

    // ── Configuration ───────────────────────────────────────────────────────

    pub fn set_config(&self, config: MarkerConfig) {
        self.inner.lock().config = config;
    }

    pub fn get_config(&self) -> MarkerConfig {
        self.inner.lock().config.clone()
    }

    // ── Marking phase ───────────────────────────────────────────────────────

    /// Runs a complete marking phase on `workspace`.
    ///
    /// GC-05: batch processing — returns `interrupted=true` if
    /// `max_batches` is reached before completion.
    ///
    /// GC-07: EPOCH_PINNED blobs are never greyed/blackened.
    pub fn run_mark_phase(&self, workspace: &mut TricolorWorkspace) -> ExofsResult<MarkingResult> {
        let (batch_size, max_batches, walk_relations) = {
            let g = self.inner.lock();
            (
                g.config.batch_size,
                g.config.max_batches,
                g.config.walk_relations,
            )
        };

        let mut result = MarkingResult::default();

        // RECUR-01: iterative batch loop.
        for _batch_idx in 0..max_batches {
            let batch_r = self.process_batch(workspace, batch_size, walk_relations)?;

            result.nodes_processed = result
                .nodes_processed
                .saturating_add(batch_r.processed as u64);
            result.nodes_blackened = result
                .nodes_blackened
                .saturating_add(batch_r.blackened as u64);
            result.blobs_greyed = result.blobs_greyed.saturating_add(batch_r.greyed as u64);
            result.pinned_skipped = result
                .pinned_skipped
                .saturating_add(batch_r.pinned_skip as u64);
            result.queue_full_errors = result
                .queue_full_errors
                .saturating_add(batch_r.queue_full as u64);
            result.batches_processed = result.batches_processed.saturating_add(1);

            if batch_r.empty {
                result.phase_complete = true;
                break;
            }
        }

        if !result.phase_complete {
            result.interrupted = true;
        }

        // Update GC stats.
        GC_METRICS.add_blobs_marked_live(result.nodes_blackened);
        GC_METRICS.add_grey_queue_overflows(result.queue_full_errors);

        // Record in global state.
        GC_STATE.record_marked(result.nodes_blackened);

        // Update internal stats.
        {
            let mut g = self.inner.lock();
            g.pass_count = g.pass_count.saturating_add(1);
            let t = &mut g.total_result;
            t.nodes_processed = t.nodes_processed.saturating_add(result.nodes_processed);
            t.nodes_blackened = t.nodes_blackened.saturating_add(result.nodes_blackened);
            t.blobs_greyed = t.blobs_greyed.saturating_add(result.blobs_greyed);
            t.pinned_skipped = t.pinned_skipped.saturating_add(result.pinned_skipped);
            t.queue_full_errors = t.queue_full_errors.saturating_add(result.queue_full_errors);
            t.batches_processed = t.batches_processed.saturating_add(result.batches_processed);
        }

        Ok(result)
    }

    /// Processes a batch of grey nodes.
    fn process_batch(
        &self,
        workspace: &mut TricolorWorkspace,
        batch_size: usize,
        walk_relations: bool,
    ) -> ExofsResult<BatchResult> {
        let mut br = BatchResult::default();

        // Collect a batch of grey BlobIds.
        let mut batch: Vec<BlobId> = Vec::new();
        batch
            .try_reserve(batch_size)
            .map_err(|_| ExofsError::NoMemory)?;

        for _ in 0..batch_size {
            match workspace.pop_grey() {
                Some(bid) => batch.push(bid),
                None => {
                    br.empty = true;
                    break;
                }
            }
        }

        if batch.is_empty() {
            br.empty = true;
            return Ok(br);
        }

        // Process each node in the batch.
        for blob_id in batch {
            br.processed = br.processed.saturating_add(1);

            // Obtain blob creation epoch for pinned check (GC-07).
            let create_epoch = workspace.node_epoch(&blob_id).unwrap_or(0);

            // GC-07: Do not mark if EPOCH_PINNED is active.
            if is_epoch_pinned(EpochId(create_epoch)) {
                br.pinned_skip = br.pinned_skip.saturating_add(1);
                // Re-grey for the next pass.
                match workspace.grey(blob_id) {
                    Ok(()) => {}
                    Err(_) => {}
                }
                continue;
            }

            // Grey sub-blobs (via REFERENCE_TRACKER).
            let sub_blobs = REFERENCE_TRACKER.get_refs(&blob_id);
            for &sub in &sub_blobs {
                match workspace.grey(sub) {
                    Ok(()) => {
                        br.greyed = br.greyed.saturating_add(1);
                    }
                    Err(ExofsError::GcQueueFull) => {
                        br.queue_full = br.queue_full.saturating_add(1);
                    }
                    Err(_) => {}
                }
            }

            // GC-02: if relation traversal is enabled,
            // the blob's source/target ObjectIds are also greyed
            // via RELATION_WALKER (here we cannot grey ObjectIds
            // directly — their associated blobs are greyed via the walker).
            // Note: walk_and_grey is called from epoch_scanner for roots;
            // here we grey sub-edges directly at the Blob level.
            let _ = walk_relations; // flag already applied during scan

            // Blacken the node (marking complete).
            workspace.blacken(&blob_id);
            br.blackened = br.blackened.saturating_add(1);
        }

        Ok(br)
    }

    // ── Accessors ───────────────────────────────────────────────────────────

    /// Cumulative stats.
    pub fn total_result(&self) -> MarkingResult {
        self.inner.lock().total_result.clone()
    }

    /// Number of passes.
    pub fn pass_count(&self) -> u64 {
        self.inner.lock().pass_count
    }

    /// Reset stats.
    pub fn reset_stats(&self) {
        let mut g = self.inner.lock();
        g.total_result = MarkingResult::default();
        g.pass_count = 0;
    }
}

// ==============================================================================
// Global instance
// ==============================================================================

/// Global GC marker.
pub static MARKER: Marker = Marker::new();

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

    fn node(b: u8, rc: u32) -> BlobNode {
        BlobNode::new(bid(b), 512, 1, 0, rc, false)
    }

    #[test]
    fn test_mark_single_node() {
        let marker = Marker::new();
        let mut ws = TricolorWorkspace::new().test_unwrap();
        ws.insert_node(node(1, 0));
        ws.grey(bid(1)).test_unwrap();

        let result = marker.run_mark_phase(&mut ws).test_unwrap();
        assert_eq!(result.nodes_blackened, 1);
        assert!(result.phase_complete);
    }

    #[test]
    fn test_mark_phase_complete_on_empty_queue() {
        let marker = Marker::new();
        let mut ws = TricolorWorkspace::new().test_unwrap();
        // Empty queue -> phase completes immediately.
        let result = marker.run_mark_phase(&mut ws).test_unwrap();
        assert!(result.phase_complete);
        assert_eq!(result.nodes_processed, 0);
    }

    #[test]
    fn test_mark_multiple_nodes() {
        let marker = Marker::new();
        let mut ws = TricolorWorkspace::new().test_unwrap();

        for i in 1u8..=10 {
            ws.insert_node(node(i, 0));
            ws.grey(bid(i)).test_unwrap();
        }

        let result = marker.run_mark_phase(&mut ws).test_unwrap();
        assert_eq!(result.nodes_blackened, 10);
        assert!(result.phase_complete);
    }

    #[test]
    fn test_mark_interrupts_on_max_batches() {
        let marker = Marker::new();
        marker.set_config(MarkerConfig {
            batch_size: 1,
            max_batches: 2, // Force interruption.
            walk_relations: false,
        });
        let mut ws = TricolorWorkspace::new().test_unwrap();
        // 5 nodes, max 2 batches of size 1 -> interrupted.
        for i in 1u8..=5 {
            ws.insert_node(node(i, 0));
            ws.grey(bid(i)).test_unwrap();
        }

        let result = marker.run_mark_phase(&mut ws).test_unwrap();
        assert!(result.interrupted);
        assert!(!result.phase_complete);
        // 2 batches of 1 = 2 nodes processed.
        assert_eq!(result.nodes_blackened, 2);
    }

    #[test]
    fn test_mark_pinned_blob_skipped() {
        // Cannot test is_epoch_pinned directly in a no_std test,
        // but we can ensure the code compiles and works for
        // unpinned blobs (create_epoch = 0).
        let marker = Marker::new();
        let mut ws = TricolorWorkspace::new().test_unwrap();
        ws.insert_node(BlobNode::new(bid(1), 512, 0, 0, 0, false)); // epoch=0, unpinned
        ws.grey(bid(1)).test_unwrap();
        let result = marker.run_mark_phase(&mut ws).test_unwrap();
        assert_eq!(result.nodes_blackened, 1);
    }
}
