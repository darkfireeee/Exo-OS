// kernel/src/fs/exofs/gc/tricolor.rs
//
// ==============================================================================
// Tricolor White/Grey/Black Algorithm for ExoFS GC
// Ring 0 . no_std . Exo-OS
//
// The tricolor algorithm is the core invariant of the GC:
//   White : object not reached from roots (candidate for collection)
//   Grey  : reached, but its children have not yet been explored
//   Black : reached AND all its children explored (definitely live)
//
// Compliance:
//   GC-02 : Relations are traversed (otherwise orphaned cycles are never collected)
//   GC-03 : grey queue bounded to MAX_GC_GREY_QUEUE = 1,000,000
//   GC-04 : try_reserve() mandatory for the grey queue
//   RECUR-01 : iterative only — explicit heap-allocated stack
//   REFCNT-01: ref_count check before any object access
// ==============================================================================

use alloc::collections::{BTreeMap, VecDeque};
use alloc::vec::Vec;
use core::fmt;

use crate::fs::exofs::core::{BlobId, ExofsError, ExofsResult};

// ==============================================================================
// Constants
// ==============================================================================

/// Upper bound of the grey queue (GC-03).
pub const MAX_GC_GREY_QUEUE: usize = 1_000_000;

/// Initial capacity allocated for the grey queue (memory/realloc trade-off).
pub const GC_GREY_QUEUE_INITIAL_CAPACITY: usize = 4096;

/// Initial size of the BlobIndex.
pub const GC_BLOB_INDEX_INITIAL_CAPACITY: usize = 8192;

/// Marking batch size per iteration (avoids holding the lock too long).
pub const GC_MARK_BATCH_SIZE: usize = 256;

// ==============================================================================
// TriColor — node color
// ==============================================================================

/// Color of a node in the tricolor algorithm.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum TriColor {
    /// Unreached. Candidate for collection if still White at the end.
    White = 0,
    /// Reached, but children not yet explored. In the grey queue.
    Grey = 1,
    /// Reached and all its children explored. Definitely live.
    Black = 2,
}

impl TriColor {
    pub fn from_u8(v: u8) -> Self {
        match v {
            0 => TriColor::White,
            1 => TriColor::Grey,
            2 => TriColor::Black,
            _ => TriColor::White,
        }
    }

    pub fn is_live(self) -> bool {
        !matches!(self, TriColor::White)
    }

    pub fn name(self) -> &'static str {
        match self {
            TriColor::White => "White",
            TriColor::Grey => "Grey",
            TriColor::Black => "Black",
        }
    }
}

impl fmt::Display for TriColor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

// ==============================================================================
// BlobNode — GC graph node
// ==============================================================================

/// Representation of a P-Blob in the tricolor graph.
#[derive(Debug, Clone)]
pub struct BlobNode {
    /// Unique blob identifier.
    pub id: BlobId,
    /// Current color in the algorithm.
    pub color: TriColor,
    /// Physical size in bytes (for bytes_freed).
    pub phys_size: u64,
    /// Blob creation epoch.
    pub create_epoch: u64,
    /// Epoch of the last known access.
    pub last_epoch: u64,
    /// Reference count at the start of the pass.
    pub ref_count: u32,
    /// true if this blob is pinned (GC-07: EPOCH_PINNED).
    pub pinned: bool,
}

impl BlobNode {
    /// Creates a new node with initial color White.
    pub fn new(
        id: BlobId,
        phys_size: u64,
        create_epoch: u64,
        last_epoch: u64,
        ref_count: u32,
        pinned: bool,
    ) -> Self {
        Self {
            id,
            color: TriColor::White,
            phys_size,
            create_epoch,
            last_epoch,
            ref_count,
            pinned,
        }
    }

    /// A blob is collectible if:
    ///   - color is White at the end of marking, AND
    ///   - ref_count == 0, AND
    ///   - not pinned (GC-07)
    pub fn is_collectible(&self) -> bool {
        self.color == TriColor::White && self.ref_count == 0 && !self.pinned
    }

    /// Transitions this node to Grey (first reach).
    pub fn mark_grey(&mut self) {
        if self.color == TriColor::White {
            self.color = TriColor::Grey;
        }
    }

    /// Transitions this node to Black (all children explored).
    pub fn mark_black(&mut self) {
        self.color = TriColor::Black;
    }
}

// ==============================================================================
// TricolorWorkspace — full workspace for a GC pass
// ==============================================================================

/// Tricolor workspace for a complete GC pass.
///
/// Contains:
///   - The index of all known blobs (BlobId -> BlobNode)
///   - The grey queue bounded to MAX_GC_GREY_QUEUE (GC-03)
///   - Marking statistics
pub struct TricolorWorkspace {
    /// Main index: BlobId -> BlobNode.
    pub nodes: BTreeMap<BlobId, BlobNode>,
    /// Grey queue (FIFO). Bounded to MAX_GC_GREY_QUEUE.
    grey_queue: VecDeque<BlobId>,
    /// Marking phase statistics.
    pub mark_stats: MarkStats,
}

impl TricolorWorkspace {
    /// Creates an empty workspace with pre-allocation.
    ///
    /// OOM-02: try_reserve before any insertion.
    pub fn new() -> ExofsResult<Self> {
        let mut grey_queue = VecDeque::new();
        grey_queue
            .try_reserve_exact(GC_GREY_QUEUE_INITIAL_CAPACITY)
            .map_err(|_| ExofsError::NoMemory)?;

        Ok(Self {
            nodes: BTreeMap::new(),
            grey_queue,
            mark_stats: MarkStats::default(),
        })
    }

    /// Inserts a node into the index.
    ///
    /// OOM-02: no try_reserve on BTreeMap (unsupported),
    /// allocation errors will be propagated by the kernel allocator.
    pub fn insert_node(&mut self, node: BlobNode) {
        self.nodes.insert(node.id, node);
    }

    /// Returns a blob's creation epoch by its BlobId.
    pub fn node_epoch(&self, id: &BlobId) -> Option<u64> {
        self.nodes.get(id).map(|n| n.create_epoch)
    }

    /// How many blobs are in the index.
    pub fn len(&self) -> usize {
        self.nodes.len()
    }

    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }

    /// Current length of the grey queue.
    pub fn grey_queue_len(&self) -> usize {
        self.grey_queue.len()
    }

    // ── Greying ──────────────────────────────────────────────────────────────

    /// Greys a blob if it is White.
    ///
    /// GC-03: returns `ExofsError::GcQueueFull` if the queue is full.
    /// GC-04: try_reserve before push.
    pub fn grey(&mut self, id: BlobId) -> ExofsResult<()> {
        // Do nothing if the blob is not in the index.
        let node = match self.nodes.get_mut(&id) {
            Some(n) => n,
            None => return Ok(()),
        };

        if node.color != TriColor::White {
            // Already Grey or Black — no need to re-grey.
            return Ok(());
        }

        // GC-03: bounded queue.
        if self.grey_queue.len() >= MAX_GC_GREY_QUEUE {
            return Err(ExofsError::GcQueueFull);
        }

        // GC-04: try_reserve before push.
        self.grey_queue
            .try_reserve_exact(1)
            .map_err(|_| ExofsError::NoMemory)?;

        node.mark_grey();
        self.grey_queue.push_back(id);
        self.mark_stats.greyed = self.mark_stats.greyed.saturating_add(1);
        Ok(())
    }

    /// Greys multiple blobs from a slice of roots.
    ///
    /// GC-06: roots come from EpochRoots slots A/B/C.
    pub fn grey_roots(&mut self, roots: &[BlobId]) -> ExofsResult<()> {
        for &id in roots {
            self.grey(id)?;
        }
        self.mark_stats.roots_greyed = self
            .mark_stats
            .roots_greyed
            .saturating_add(roots.len() as u64);
        Ok(())
    }

    // ── Marking ──────────────────────────────────────────────────────────────

    /// Pops the next Grey blob from the queue.
    pub fn pop_grey(&mut self) -> Option<BlobId> {
        self.grey_queue.pop_front()
    }

    /// Marks a blob Black (all its children explored).
    ///
    /// Returns `true` if the blob existed and is now Black.
    pub fn blacken(&mut self, id: &BlobId) -> bool {
        match self.nodes.get_mut(id) {
            Some(n) if n.color == TriColor::Grey => {
                n.mark_black();
                self.mark_stats.marked_black = self.mark_stats.marked_black.saturating_add(1);
                true
            }
            _ => false,
        }
    }

    /// Current color of a blob (None if unknown).
    pub fn color_of(&self, id: &BlobId) -> Option<TriColor> {
        self.nodes.get(id).map(|n| n.color)
    }

    // ── Sweeping ─────────────────────────────────────────────────────────────

    /// Collects all remaining White blobs (candidates for deletion).
    ///
    /// A White blob is collectible only if:
    ///   - ref_count == 0 (REFCNT-01)
    ///   - not pinned (GC-07)
    ///
    /// Returns the list of blobs to delete along with their sizes.
    pub fn collect_white(&self) -> Vec<(BlobId, u64)> {
        let mut result = Vec::new();
        for node in self.nodes.values() {
            if node.is_collectible() {
                result.push((node.id, node.phys_size));
            }
        }
        result
    }

    /// Counts blobs by color.
    pub fn color_counts(&self) -> (usize, usize, usize) {
        let mut white = 0usize;
        let mut grey = 0usize;
        let mut black = 0usize;
        for node in self.nodes.values() {
            match node.color {
                TriColor::White => white += 1,
                TriColor::Grey => grey += 1,
                TriColor::Black => black += 1,
            }
        }
        (white, grey, black)
    }

    /// Verifies the tricolor invariant: no direct black->white edge.
    ///
    /// Called in debug mode to detect violations.
    /// A Black blob cannot have a White child in the graph.
    /// (This check requires the walker — called by the marker.)
    pub fn validate_no_black_to_white(&self, _edges: &[(BlobId, BlobId)]) -> bool {
        // Check: for each edge (src, dst), if src is Black then dst cannot be White.
        for (src, dst) in _edges {
            let src_color = self.color_of(src).unwrap_or(TriColor::White);
            let dst_color = self.color_of(dst).unwrap_or(TriColor::White);
            if src_color == TriColor::Black && dst_color == TriColor::White {
                return false;
            }
        }
        true
    }
}

// ==============================================================================
// MarkStats — marking phase statistics
// ==============================================================================

/// Statistics collected during the marking phase.
#[derive(Debug, Default, Clone)]
pub struct MarkStats {
    /// Blobs greyed from roots.
    pub roots_greyed: u64,
    /// Total blobs greyed (roots + propagation).
    pub greyed: u64,
    /// Blobs marked Black.
    pub marked_black: u64,
    /// Blobs traversed by the marker.
    pub traversed: u64,
    /// Number of times the grey queue overflowed (GC-03: Err returned).
    pub queue_overflows: u64,
    /// Relation edges traversed (GC-02).
    pub relation_edges: u64,
    /// Marking iterations.
    pub mark_iterations: u64,
}

impl fmt::Display for MarkStats {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "MarkStats[roots={} greyed={} black={} traversed={} overflows={} \
             rel_edges={} iters={}]",
            self.roots_greyed,
            self.greyed,
            self.marked_black,
            self.traversed,
            self.queue_overflows,
            self.relation_edges,
            self.mark_iterations,
        )
    }
}

// ==============================================================================
// SweepResult — sweep phase result
// ==============================================================================

/// Result of the sweep phase.
#[derive(Debug, Default, Clone)]
pub struct SweepResult {
    /// Blobs actually collected (were White with ref_count=0).
    pub blobs_swept: u64,
    /// Bytes freed.
    pub bytes_freed: u64,
    /// Blobs that were White but not collected (EPOCH_PINNED or ref_count > 0).
    pub blobs_skipped: u64,
    /// Blobs added to the DeferredDeleteQueue.
    pub deferred_count: u64,
}

impl fmt::Display for SweepResult {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "SweepResult[swept={} freed={}B skipped={} deferred={}]",
            self.blobs_swept, self.bytes_freed, self.blobs_skipped, self.deferred_count,
        )
    }
}

// ==============================================================================
// Utilities
// ==============================================================================

/// Checks that the grey queue is not full before an insertion.
///
/// GC-03: used in the marker to report if full.
pub fn grey_queue_has_room(workspace: &TricolorWorkspace) -> bool {
    workspace.grey_queue_len() < MAX_GC_GREY_QUEUE
}

/// Computes the grey queue fill ratio in percent.
pub fn grey_queue_fill_ratio_x100(workspace: &TricolorWorkspace) -> u64 {
    let len = workspace.grey_queue_len() as u64;
    let max = MAX_GC_GREY_QUEUE as u64;
    if max == 0 {
        return 100;
    }
    len.saturating_mul(100) / max
}

// ==============================================================================
// Tests
// ==============================================================================

#[cfg(test)]
use crate::fs::exofs::test_support::TestUnwrapExt;
#[cfg(test)]
mod tests {
    use super::*;

    fn make_blob_id(b: u8) -> BlobId {
        let mut arr = [0u8; 32];
        arr[0] = b;
        BlobId(arr)
    }

    fn make_node(id: BlobId) -> BlobNode {
        BlobNode::new(id, 4096, 1, 2, 0, false)
    }

    #[test]
    fn test_tricolor_new_and_insert() {
        let mut ws = TricolorWorkspace::new().test_unwrap();
        let id = make_blob_id(1);
        ws.insert_node(make_node(id));
        assert_eq!(ws.len(), 1);
        assert_eq!(ws.color_of(&id), Some(TriColor::White));
    }

    #[test]
    fn test_grey_and_blacken() {
        let mut ws = TricolorWorkspace::new().test_unwrap();
        let id = make_blob_id(2);
        ws.insert_node(make_node(id));

        ws.grey(id).test_unwrap();
        assert_eq!(ws.color_of(&id), Some(TriColor::Grey));
        assert_eq!(ws.grey_queue_len(), 1);

        let popped = ws.pop_grey();
        assert_eq!(popped, Some(id));

        ws.blacken(&id);
        assert_eq!(ws.color_of(&id), Some(TriColor::Black));
    }

    #[test]
    fn test_grey_already_grey_ignored() {
        let mut ws = TricolorWorkspace::new().test_unwrap();
        let id = make_blob_id(3);
        ws.insert_node(make_node(id));
        ws.grey(id).test_unwrap();
        ws.grey(id).test_unwrap(); // duplicate
        assert_eq!(ws.grey_queue_len(), 1); // not doubled
    }

    #[test]
    fn test_collect_white_with_ref_zero() {
        let mut ws = TricolorWorkspace::new().test_unwrap();
        let id = make_blob_id(4);
        ws.insert_node(BlobNode::new(id, 1024, 1, 2, 0, false));
        let whites = ws.collect_white();
        assert_eq!(whites.len(), 1);
        assert_eq!(whites[0].1, 1024);
    }

    #[test]
    fn test_collect_white_skips_pinned() {
        let mut ws = TricolorWorkspace::new().test_unwrap();
        let id = make_blob_id(5);
        ws.insert_node(BlobNode::new(id, 1024, 1, 2, 0, true)); // pinned=true
        let whites = ws.collect_white();
        assert!(whites.is_empty());
    }

    #[test]
    fn test_collect_white_skips_nonzero_ref() {
        let mut ws = TricolorWorkspace::new().test_unwrap();
        let id = make_blob_id(6);
        ws.insert_node(BlobNode::new(id, 1024, 1, 2, 1, false)); // ref_count=1
        let whites = ws.collect_white();
        assert!(whites.is_empty());
    }

    #[test]
    fn test_color_counts() {
        let mut ws = TricolorWorkspace::new().test_unwrap();
        let id1 = make_blob_id(7);
        let id2 = make_blob_id(8);
        let id3 = make_blob_id(9);
        ws.insert_node(make_node(id1));
        ws.insert_node(make_node(id2));
        ws.insert_node(make_node(id3));
        ws.grey(id1).test_unwrap();
        ws.grey(id2).test_unwrap();
        ws.blacken(&id1);
        let (w, g, b) = ws.color_counts();
        assert_eq!(w, 1);
        assert_eq!(g, 1);
        assert_eq!(b, 1);
    }

    #[test]
    fn test_grey_roots() {
        let mut ws = TricolorWorkspace::new().test_unwrap();
        let ids: Vec<BlobId> = (10..15).map(make_blob_id).collect();
        for &id in &ids {
            ws.insert_node(make_node(id));
        }
        ws.grey_roots(&ids).test_unwrap();
        assert_eq!(ws.grey_queue_len(), 5);
        assert_eq!(ws.mark_stats.roots_greyed, 5);
    }

    #[test]
    fn test_tricolor_display() {
        assert_eq!(TriColor::White.to_string(), "White");
        assert_eq!(TriColor::Grey.to_string(), "Grey");
        assert_eq!(TriColor::Black.to_string(), "Black");
    }

    #[test]
    fn test_mark_stats_display() {
        let s = MarkStats {
            greyed: 42,
            marked_black: 30,
            ..Default::default()
        };
        let d = alloc::format!("{}", s);
        assert!(d.contains("greyed=42"));
    }
}
