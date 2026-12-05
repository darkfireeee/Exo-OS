// kernel/src/fs/exofs/gc/cycle_detector.rs
//
// ==============================================================================
// Cycle Detector in the ExoFS Blob Graph
// Ring 0 . no_std . Exo-OS
//
// This module implements cycle detection in the blob reference graph
// (blob -> sub-blobs), using a colored iterative DFS.
//
// For each sub-blob, its children are explored. A back-edge to a node
// currently being visited (DFS_GREY) indicates a cycle.
//
// Compliance:
//   GC-02 : blob cycles linked by Relations are detected
//   RECUR-01 : iterative DFS only, heap-allocated stack
//   OOM-02 : try_reserve before every push
//   ARITH-02 : checked_add / saturating_*
//   DAG-01 : no imports from ipc/, process/, arch/
// ==============================================================================

use alloc::collections::BTreeMap;
use alloc::collections::BTreeSet;
use alloc::vec::Vec;
use core::fmt;

use crate::fs::exofs::core::{BlobId, ExofsError, ExofsResult};
use crate::fs::exofs::gc::reference_tracker::REFERENCE_TRACKER;
use crate::scheduler::sync::spinlock::SpinLock;

// ==============================================================================
// Constants
// ==============================================================================

/// Maximum limit of nodes in a detected cycle.
pub const MAX_CYCLE_MEMBERS: usize = 4096;

/// Limit of cycles to return per pass.
pub const MAX_CYCLES_PER_PASS: usize = 256;

/// Maximum depth of the DFS stack.
pub const MAX_DFS_STACK_DEPTH: usize = 65536;

// ==============================================================================
// DfsColor — DFS color (distinct from TriColor)
// ==============================================================================

/// Color used for cycle-detection DFS.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DfsColor {
    /// Unvisited.
    White,
    /// Currently visiting (on the DFS stack).
    Grey,
    /// Fully visited.
    Black,
}

// ==============================================================================
// DetectedCycle — a detected cycle
// ==============================================================================

/// A cycle detected in the blob graph.
#[derive(Debug, Clone)]
pub struct DetectedCycle {
    /// Cycle members (in detection order).
    pub members: Vec<BlobId>,
    /// Cycle entry node (the blob that closes the loop).
    pub entry: BlobId,
    /// Total size in bytes of blobs in the cycle
    /// (approximation — sum of sizes if known).
    pub total_size_hint: u64,
}

impl DetectedCycle {
    /// Cycle length.
    pub fn len(&self) -> usize {
        self.members.len()
    }

    /// Contains a given blob?
    pub fn contains(&self, blob_id: &BlobId) -> bool {
        self.members.contains(blob_id)
    }
}

impl fmt::Display for DetectedCycle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "Cycle[entry={:?} len={} total_hint={}]",
            self.entry,
            self.members.len(),
            self.total_size_hint,
        )
    }
}

// ==============================================================================
// CycleDetectStats — statistics
// ==============================================================================

/// Cycle detection statistics.
#[derive(Debug, Default, Clone)]
pub struct CycleDetectStats {
    /// Visited nodes.
    pub nodes_visited: u64,
    /// Traversed edges.
    pub edges_traversed: u64,
    /// Detected cycles.
    pub cycles_found: u64,
    /// Total cycle members.
    pub total_cycle_nodes: u64,
    /// Detection passes.
    pub passes: u64,
    /// OOM errors (try_reserve).
    pub oom_errors: u64,
    /// Overflowed nodes (max stack depth).
    pub stack_overflows: u64,
}

impl fmt::Display for CycleDetectStats {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "CycleStats[visited={} edges={} cycles={} nodes_in_cycles={} passes={}]",
            self.nodes_visited,
            self.edges_traversed,
            self.cycles_found,
            self.total_cycle_nodes,
            self.passes,
        )
    }
}

// ==============================================================================
// DfsFrame — DFS stack element
// ==============================================================================

/// Entry on the iterative DFS stack.
#[derive(Debug, Clone)]
struct DfsFrame {
    /// Current BlobId.
    blob_id: BlobId,
    /// Index into the children list (for re-entry).
    child_index: usize,
}

// ==============================================================================
// CycleDetectorInner — internal state
// ==============================================================================

struct CycleDetectorInner {
    total_stats: CycleDetectStats,
    pass_count: u64,
    /// Last detected cycles.
    last_cycles: Vec<DetectedCycle>,
}

// ==============================================================================
// CycleDetector — thread-safe facade
// ==============================================================================

/// Cycle detector in the blob graph.
pub struct CycleDetector {
    inner: SpinLock<CycleDetectorInner>,
}

impl CycleDetector {
    pub const fn new() -> Self {
        Self {
            inner: SpinLock::new(CycleDetectorInner {
                total_stats: CycleDetectStats {
                    nodes_visited: 0,
                    edges_traversed: 0,
                    cycles_found: 0,
                    total_cycle_nodes: 0,
                    passes: 0,
                    oom_errors: 0,
                    stack_overflows: 0,
                },
                pass_count: 0,
                last_cycles: Vec::new(),
            }),
        }
    }

    // ── Main detection ───────────────────────────────────────────────────────

    /// Detects cycles in the blob graph passed as a parameter.
    ///
    /// RECUR-01: iterative DFS with heap-allocated stack.
    ///
    /// # Arguments
    /// - `blob_ids`: set of all known BlobIds.
    ///
    /// # Returns
    /// Vector of detected cycles (at most `MAX_CYCLES_PER_PASS`).
    pub fn detect_cycles(&self, blob_ids: &[BlobId]) -> ExofsResult<Vec<DetectedCycle>> {
        let mut colors: BTreeMap<BlobId, DfsColor> = BTreeMap::new();
        let mut parent: BTreeMap<BlobId, BlobId> = BTreeMap::new();
        let mut cycles: Vec<DetectedCycle> = Vec::new();
        let mut stats = CycleDetectStats::default();

        // Initialize all colors to White.
        for &bid in blob_ids {
            colors.insert(bid, DfsColor::White);
        }

        // Launch a DFS from each unvisited node.
        // RECUR-01: iterate over the list of nodes.
        for &start in blob_ids {
            if cycles.len() >= MAX_CYCLES_PER_PASS {
                break;
            }

            if colors.get(&start) == Some(&DfsColor::Black) {
                continue;
            }

            // Iterative DFS from `start`.
            self.dfs_iterative(start, &mut colors, &mut parent, &mut cycles, &mut stats)?;
        }

        stats.passes = 1;

        // Update internal stats.
        {
            let mut g = self.inner.lock();
            g.pass_count = g.pass_count.saturating_add(1);
            let t = &mut g.total_stats;
            t.nodes_visited = t.nodes_visited.saturating_add(stats.nodes_visited);
            t.edges_traversed = t.edges_traversed.saturating_add(stats.edges_traversed);
            t.cycles_found = t.cycles_found.saturating_add(cycles.len() as u64);
            t.total_cycle_nodes = t
                .total_cycle_nodes
                .saturating_add(cycles.iter().map(|c| c.len() as u64).sum::<u64>());
            t.passes = t.passes.saturating_add(1);
            t.oom_errors = t.oom_errors.saturating_add(stats.oom_errors);
            t.stack_overflows = t.stack_overflows.saturating_add(stats.stack_overflows);
            g.last_cycles = cycles.clone();
        }

        Ok(cycles)
    }

    /// Iterative DFS from a source node.
    ///
    /// Uses an explicit stack (RECUR-01) — never recursive.
    fn dfs_iterative(
        &self,
        start: BlobId,
        colors: &mut BTreeMap<BlobId, DfsColor>,
        parent: &mut BTreeMap<BlobId, BlobId>,
        cycles: &mut Vec<DetectedCycle>,
        stats: &mut CycleDetectStats,
    ) -> ExofsResult<()> {
        // DFS stack.
        let mut stack: Vec<DfsFrame> = Vec::new();
        stack.try_reserve(64).map_err(|_| ExofsError::NoMemory)?;

        // Preload children of `start`.
        let children_start = REFERENCE_TRACKER.get_refs(&start);

        // Grey the starting node.
        colors.insert(start, DfsColor::Grey);
        stats.nodes_visited = stats.nodes_visited.saturating_add(1);

        stack.push(DfsFrame {
            blob_id: start,
            child_index: 0,
        });

        // RECUR-01: iterative loop.
        while !stack.is_empty() {
            if stack.len() > MAX_DFS_STACK_DEPTH {
                stats.stack_overflows = stats.stack_overflows.saturating_add(1);
                // Trim the stack to prevent overflow.
                stack.pop();
                continue;
            }
            let frame = match stack.last_mut() {
                Some(f) => f,
                None => break,
            };

            let current = frame.blob_id;

            // Obtain the children of the current node.
            let children = REFERENCE_TRACKER.get_refs(&current);
            let child_idx = frame.child_index;

            if child_idx >= children.len() {
                // All children processed: blacken this node and pop.
                colors.insert(current, DfsColor::Black);
                stack.pop();
                continue;
            }

            // Advance the child index.
            // Note: we must re-borrow `stack.last_mut()` after the borrow
            // — update the index independently.
            let child = children[child_idx];
            // Increment the current child index.
            if let Some(f) = stack.last_mut() {
                f.child_index = f.child_index.saturating_add(1);
            }

            stats.edges_traversed = stats.edges_traversed.saturating_add(1);

            match colors.get(&child).copied().unwrap_or(DfsColor::White) {
                DfsColor::White => {
                    // Unvisited node: continue the DFS.
                    colors.insert(child, DfsColor::Grey);
                    stats.nodes_visited = stats.nodes_visited.saturating_add(1);
                    parent.insert(child, current);

                    if stack.len() < MAX_DFS_STACK_DEPTH {
                        stack.try_reserve(1).map_err(|_| ExofsError::NoMemory)?;
                        stack.push(DfsFrame {
                            blob_id: child,
                            child_index: 0,
                        });
                    }
                }
                DfsColor::Grey => {
                    // Back edge -> CYCLE detected!
                    if cycles.len() < MAX_CYCLES_PER_PASS {
                        let cycle = self.extract_cycle(child, current, parent)?;
                        cycles.try_reserve(1).map_err(|_| ExofsError::NoMemory)?;
                        cycles.push(cycle);
                    }
                }
                DfsColor::Black => {
                    // Already completely visited node: no cycle here.
                }
            }

            // Avoid double borrows — `children` are re-fetched on each iteration.
            let _ = children_start.len(); // Silence unused warning.
        }

        Ok(())
    }

    /// Extracts the members of a detected cycle from the parent graph.
    ///
    /// RECUR-01: iterative walk up the parent chain.
    fn extract_cycle(
        &self,
        cycle_entry: BlobId,
        cycle_close: BlobId,
        parent: &BTreeMap<BlobId, BlobId>,
    ) -> ExofsResult<DetectedCycle> {
        let mut members: Vec<BlobId> = Vec::new();
        let mut visited: BTreeSet<BlobId> = BTreeSet::new();

        // Walk up from cycle_close until finding cycle_entry.
        let mut current = cycle_close;
        loop {
            if members.len() >= MAX_CYCLE_MEMBERS {
                break;
            }
            if !visited.insert(current) {
                break; // Loop detected while walking up.
            }
            members.try_reserve(1).map_err(|_| ExofsError::NoMemory)?;
            members.push(current);

            if current == cycle_entry {
                break;
            }

            match parent.get(&current) {
                Some(&p) => current = p,
                None => break,
            }
        }

        members.reverse();

        Ok(DetectedCycle {
            entry: cycle_entry,
            total_size_hint: 0, // To be filled if sizes are known.
            members,
        })
    }

    // ── Cycle member blobs ──────────────────────────────────────────────────

    /// Collects all BlobIds that belong to at least one cycle.
    pub fn all_cycle_members(&self, cycles: &[DetectedCycle]) -> BTreeSet<BlobId> {
        let mut set = BTreeSet::new();
        for cycle in cycles {
            for &bid in &cycle.members {
                set.insert(bid);
            }
        }
        set
    }

    /// Checks whether a BlobId is a member of a known cycle.
    pub fn is_in_cycle(&self, blob_id: &BlobId, cycles: &[DetectedCycle]) -> bool {
        cycles.iter().any(|c| c.contains(blob_id))
    }

    // ── Accessors ───────────────────────────────────────────────────────────

    /// Cumulative stats.
    pub fn total_stats(&self) -> CycleDetectStats {
        self.inner.lock().total_stats.clone()
    }

    /// Last detected cycles.
    pub fn last_cycles(&self) -> Vec<DetectedCycle> {
        self.inner.lock().last_cycles.clone()
    }

    /// Number of passes.
    pub fn pass_count(&self) -> u64 {
        self.inner.lock().pass_count
    }

    /// Reset stats.
    pub fn reset_stats(&self) {
        let mut g = self.inner.lock();
        g.total_stats = CycleDetectStats::default();
        g.pass_count = 0;
        g.last_cycles.clear();
    }
}

// ==============================================================================
// Global instance
// ==============================================================================

/// Global GC cycle detector.
pub static CYCLE_DETECTOR: CycleDetector = CycleDetector::new();

// ==============================================================================
// Tests
// ==============================================================================

#[cfg(test)]
use crate::fs::exofs::test_support::TestUnwrapExt;
#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::exofs::core::BlobId;

    fn bid(b: u8) -> BlobId {
        let mut a = [0u8; 32];
        a[0] = b;
        BlobId(a)
    }

    #[test]
    fn test_empty_graph_no_cycles() {
        let detector = CycleDetector::new();
        let cycles = detector.detect_cycles(&[]).test_unwrap();
        assert!(cycles.is_empty());
    }

    #[test]
    fn test_single_node_no_cycle() {
        let detector = CycleDetector::new();
        let cycles = detector.detect_cycles(&[bid(1)]).test_unwrap();
        // No edges = no cycle.
        assert!(cycles.is_empty());
    }

    #[test]
    fn test_detected_cycle_display() {
        let c = DetectedCycle {
            members: alloc::vec![bid(1), bid(2)],
            entry: bid(1),
            total_size_hint: 1024,
        };
        assert!(c.contains(&bid(1)));
        assert!(!c.contains(&bid(5)));
        assert_eq!(c.len(), 2);
    }

    #[test]
    fn test_all_cycle_members() {
        let detector = CycleDetector::new();
        let c1 = DetectedCycle {
            members: alloc::vec![bid(1), bid(2)],
            entry: bid(1),
            total_size_hint: 0,
        };
        let c2 = DetectedCycle {
            members: alloc::vec![bid(3), bid(4)],
            entry: bid(3),
            total_size_hint: 0,
        };
        let members = detector.all_cycle_members(&[c1, c2]);
        assert_eq!(members.len(), 4);
        assert!(members.contains(&bid(1)));
        assert!(members.contains(&bid(4)));
    }

    #[test]
    fn test_stats_initial() {
        let detector = CycleDetector::new();
        let stats = detector.total_stats();
        assert_eq!(stats.cycles_found, 0);
        assert_eq!(stats.passes, 0);
    }
}
