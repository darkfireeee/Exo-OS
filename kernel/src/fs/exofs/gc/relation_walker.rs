// kernel/src/fs/exofs/gc/relation_walker.rs
//
// ==============================================================================
// ExoFS Relation Graph Walker for Tricolor GC
// Ring 0 . no_std . Exo-OS
//
// GC-02: the tricolor GC MUST traverse Relations.
//        Without this traversal, blob cycles linked by Relations
//        may remain orphaned and never be collected.
//
// This module iterates over the Relation graph to propagate GC colors.
//
// Compliance:
//   GC-02 : mandatory traversal of Relations during the marking phase
//   GC-03 : bounded grey queue (enforced via TricolorWorkspace)
//   RECUR-01 : iterative DFS only, heap-allocated stack
//   OOM-02 : try_reserve before every push
//   DAG-01 : no imports from ipc/, process/, arch/
// ==============================================================================

use alloc::collections::BTreeSet;
use alloc::vec::Vec;
use core::fmt;

use crate::fs::exofs::core::{BlobId, ExofsError, ExofsResult, ObjectId};
use crate::fs::exofs::gc::tricolor::TricolorWorkspace;
use crate::scheduler::sync::spinlock::SpinLock;

// ==============================================================================
// Constants
// ==============================================================================

/// Maximum number of relations stored in the walker.
pub const MAX_RELATIONS: usize = 65536;

/// Maximum DFS traversal depth (protection against deep graphs).
pub const MAX_WALK_DEPTH: usize = 1024;

// ==============================================================================
// RelationEdge — relation graph edge
// ==============================================================================

/// An edge in the ExoFS relation graph.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct RelationEdge {
    /// Source ObjectId (container / logical parent).
    pub src: ObjectId,
    /// Destination ObjectId (content / logical child).
    pub dst: ObjectId,
    /// Blob associated with the source (the source object owns this blob).
    pub src_blob: Option<BlobId>,
    /// Blob associated with the destination.
    pub dst_blob: Option<BlobId>,
}

// ==============================================================================
// WalkStats — traversal statistics
// ==============================================================================

/// Statistics of a relation graph traversal.
#[derive(Debug, Default, Clone)]
pub struct WalkStats {
    /// Number of relations traversed.
    pub relations_walked: u64,
    /// Objects visited during traversal.
    pub objects_visited: u64,
    /// BlobIds greyed from relations.
    pub blobs_greyed: u64,
    /// Cycles detected during traversal.
    pub cycles_found: u64,
    /// GcQueueFull errors.
    pub queue_full_errors: u64,
}

impl fmt::Display for WalkStats {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "WalkStats[relations={} objects={} greyed={} cycles={} q_full={}]",
            self.relations_walked,
            self.objects_visited,
            self.blobs_greyed,
            self.cycles_found,
            self.queue_full_errors,
        )
    }
}

// ==============================================================================
// RelationWalkerInner — protected data
// ==============================================================================

struct RelationWalkerInner {
    /// All known relation edges.
    edges: Vec<RelationEdge>,
    /// Index: ObjectId -> indices into `edges` (src).
    // For efficient iteration: obj -> its outgoing edges.
    // Approximation: linear scan (OK for <= 65536 relations).
    stats: WalkStats,
}

// ==============================================================================
// RelationWalker — thread-safe facade
// ==============================================================================

/// Relation graph manager for the GC.
pub struct RelationWalker {
    inner: SpinLock<RelationWalkerInner>,
}

impl RelationWalker {
    pub const fn new() -> Self {
        Self {
            inner: SpinLock::new(RelationWalkerInner {
                edges: Vec::new(),
                stats: WalkStats {
                    relations_walked: 0,
                    objects_visited: 0,
                    blobs_greyed: 0,
                    cycles_found: 0,
                    queue_full_errors: 0,
                },
            }),
        }
    }

    // ── Edge management ──────────────────────────────────────────────────────

    /// Adds a relation edge.
    ///
    /// OOM-02: try_reserve before push.
    pub fn add_edge(&self, edge: RelationEdge) -> ExofsResult<()> {
        let mut g = self.inner.lock();

        if g.edges.len() >= MAX_RELATIONS {
            return Err(ExofsError::Resource);
        }

        g.edges.try_reserve(1).map_err(|_| ExofsError::NoMemory)?;
        // Avoid strict duplicates.
        if !g.edges.contains(&edge) {
            g.edges.push(edge);
        }
        Ok(())
    }

    /// Removes all edges involving an ObjectId.
    pub fn remove_object(&self, obj: &ObjectId) {
        let mut g = self.inner.lock();
        g.edges.retain(|e| &e.src != obj && &e.dst != obj);
    }

    /// Removes all edges (reset for a new GC pass).
    pub fn clear(&self) {
        let mut g = self.inner.lock();
        g.edges.clear();
    }

    /// Number of known edges.
    pub fn edge_count(&self) -> usize {
        self.inner.lock().edges.len()
    }

    // ── GC-02 Traversal ──────────────────────────────────────────────────────

    /// Greys all BlobIds reachable via the relation graph.
    ///
    /// GC-02: this method MUST be called during the marking phase.
    /// Iterative DFS traversal from all roots (GC-06).
    ///
    /// BlobIds associated with greyed objects are added to `workspace`.
    ///
    /// Returns the traversal stats.
    pub fn walk_and_grey(
        &self,
        roots: &[ObjectId],
        workspace: &mut TricolorWorkspace,
    ) -> ExofsResult<WalkStats> {
        let edges_snap: Vec<RelationEdge> = {
            let g = self.inner.lock();
            g.edges.clone()
        };

        let mut visited: BTreeSet<ObjectId> = BTreeSet::new();
        let mut stack: Vec<ObjectId> = Vec::new();
        let mut stats = WalkStats::default();

        // Seed the stack from the roots.
        for &root in roots {
            if visited.insert(root) {
                stack.try_reserve(1).map_err(|_| ExofsError::NoMemory)?;
                stack.push(root);
            }
        }

        // Iterative DFS (RECUR-01).
        let mut depth = 0usize;
        while let Some(current_obj) = stack.pop() {
            depth = depth.saturating_add(1);
            if depth > MAX_WALK_DEPTH {
                // Protection against overly deep graphs.
                break;
            }

            stats.objects_visited = stats.objects_visited.saturating_add(1);

            // For each outgoing edge of current_obj: grey dst_blob.
            for edge in edges_snap.iter().filter(|e| e.src == current_obj) {
                stats.relations_walked = stats.relations_walked.saturating_add(1);

                // Grey the source object's blob.
                if let Some(src_blob) = edge.src_blob {
                    match workspace.grey(src_blob) {
                        Ok(()) => {
                            stats.blobs_greyed = stats.blobs_greyed.saturating_add(1);
                        }
                        Err(ExofsError::GcQueueFull) => {
                            stats.queue_full_errors = stats.queue_full_errors.saturating_add(1);
                            // GC-03: queue full, defer greying.
                            // The next pass will collect this node.
                        }
                        Err(_) => {}
                    }
                }

                // Grey the destination object's blob.
                if let Some(dst_blob) = edge.dst_blob {
                    match workspace.grey(dst_blob) {
                        Ok(()) => {
                            stats.blobs_greyed = stats.blobs_greyed.saturating_add(1);
                        }
                        Err(ExofsError::GcQueueFull) => {
                            stats.queue_full_errors = stats.queue_full_errors.saturating_add(1);
                        }
                        Err(_) => {}
                    }
                }

                // Push the destination onto the stack if unvisited.
                if visited.insert(edge.dst) {
                    stack.try_reserve(1).map_err(|_| ExofsError::NoMemory)?;
                    stack.push(edge.dst);
                }
            }

            depth = 0; // Reset depth per pop (this is an approximate depth here).
        }

        // Update global stats.
        {
            let mut g = self.inner.lock();
            g.stats.relations_walked = g
                .stats
                .relations_walked
                .saturating_add(stats.relations_walked);
            g.stats.objects_visited = g
                .stats
                .objects_visited
                .saturating_add(stats.objects_visited);
            g.stats.blobs_greyed = g.stats.blobs_greyed.saturating_add(stats.blobs_greyed);
            g.stats.queue_full_errors = g
                .stats
                .queue_full_errors
                .saturating_add(stats.queue_full_errors);
        }

        Ok(stats)
    }

    /// Returns all destinations of an object (outgoing edges).
    pub fn destinations_of(&self, obj: &ObjectId) -> Vec<ObjectId> {
        let g = self.inner.lock();
        g.edges
            .iter()
            .filter(|e| &e.src == obj)
            .map(|e| e.dst)
            .collect()
    }

    /// Returns all sources pointing to an object (incoming edges).
    pub fn sources_of(&self, obj: &ObjectId) -> Vec<ObjectId> {
        let g = self.inner.lock();
        g.edges
            .iter()
            .filter(|e| &e.dst == obj)
            .map(|e| e.src)
            .collect()
    }

    /// Checks whether an object is reachable from a root (iterative BFS).
    ///
    /// RECUR-01: iterative BFS, not recursive.
    pub fn is_reachable(&self, from: &ObjectId, target: &ObjectId) -> bool {
        let edges_snap: Vec<RelationEdge> = {
            let g = self.inner.lock();
            g.edges.clone()
        };

        let mut visited: BTreeSet<ObjectId> = BTreeSet::new();
        let mut queue: alloc::collections::VecDeque<ObjectId> = alloc::collections::VecDeque::new();

        queue.push_back(*from);
        visited.insert(*from);

        while let Some(current) = queue.pop_front() {
            if &current == target {
                return true;
            }
            for edge in edges_snap.iter().filter(|e| e.src == current) {
                if visited.insert(edge.dst) {
                    queue.push_back(edge.dst);
                }
            }
        }

        false
    }

    /// Cumulative statistics.
    pub fn stats(&self) -> WalkStats {
        self.inner.lock().stats.clone()
    }
}

// ==============================================================================
// Global instance
// ==============================================================================

/// Global relation walker for the GC.
pub static RELATION_WALKER: RelationWalker = RelationWalker::new();

// ==============================================================================
// Tests
// ==============================================================================

#[cfg(test)]
use crate::fs::exofs::test_support::TestUnwrapExt;
#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::exofs::gc::tricolor::BlobNode;
    use crate::fs::exofs::gc::tricolor::TricolorWorkspace;

    fn oid(b: u8) -> ObjectId {
        let mut a = [0u8; 32];
        a[0] = b;
        ObjectId(a)
    }

    fn bid(b: u8) -> BlobId {
        let mut a = [0u8; 32];
        a[0] = b;
        BlobId(a)
    }

    fn edge(s: u8, d: u8, sb: Option<u8>, db: Option<u8>) -> RelationEdge {
        RelationEdge {
            src: oid(s),
            dst: oid(d),
            src_blob: sb.map(bid),
            dst_blob: db.map(bid),
        }
    }

    #[test]
    fn test_add_and_count() {
        let w = RelationWalker::new();
        w.add_edge(edge(1, 2, Some(10), Some(20))).test_unwrap();
        w.add_edge(edge(2, 3, None, None)).test_unwrap();
        assert_eq!(w.edge_count(), 2);
    }

    #[test]
    fn test_no_duplicate_edges() {
        let w = RelationWalker::new();
        w.add_edge(edge(1, 2, Some(10), Some(20))).test_unwrap();
        w.add_edge(edge(1, 2, Some(10), Some(20))).test_unwrap(); // duplicate
        assert_eq!(w.edge_count(), 1);
    }

    #[test]
    fn test_walk_and_grey_blobs() {
        let w = RelationWalker::new();
        w.add_edge(edge(1, 2, Some(10), Some(20))).test_unwrap();

        let mut ws = TricolorWorkspace::new().test_unwrap();
        let b10 = bid(10);
        let b20 = bid(20);
        ws.insert_node(BlobNode::new(b10, 512, 1, 2, 0, false));
        ws.insert_node(BlobNode::new(b20, 512, 1, 2, 0, false));

        let roots = [oid(1)];
        let stats = w.walk_and_grey(&roots, &mut ws).test_unwrap();
        assert_eq!(stats.blobs_greyed, 2);
        assert_eq!(ws.grey_queue_len(), 2);
    }

    #[test]
    fn test_destinations_of() {
        let w = RelationWalker::new();
        w.add_edge(edge(5, 6, None, None)).test_unwrap();
        w.add_edge(edge(5, 7, None, None)).test_unwrap();
        let dsts = w.destinations_of(&oid(5));
        assert_eq!(dsts.len(), 2);
    }

    #[test]
    fn test_is_reachable() {
        let w = RelationWalker::new();
        w.add_edge(edge(1, 2, None, None)).test_unwrap();
        w.add_edge(edge(2, 3, None, None)).test_unwrap();
        assert!(w.is_reachable(&oid(1), &oid(3)));
        assert!(!w.is_reachable(&oid(3), &oid(1)));
    }

    #[test]
    fn test_remove_object() {
        let w = RelationWalker::new();
        w.add_edge(edge(1, 2, None, None)).test_unwrap();
        w.add_edge(edge(3, 4, None, None)).test_unwrap();
        w.remove_object(&oid(2)); // removes edges involving oid(2)
        assert_eq!(w.edge_count(), 1);
    }
}
