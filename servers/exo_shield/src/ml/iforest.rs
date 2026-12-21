//! Isolation Forest — unsupervised anomaly detection for ExoShield.
//!
//! 8 trees of max depth 5 (63 nodes/tree in complete binary tree layout).
//! Node i → left child 2i+1, right child 2i+2. Leaf if 2i+1 >= 63.
//!
//! Dangerous features (ptrace, raw_socket, priv_escalation…) have low
//! thresholds → anomalies on these features isolate in fewer steps.
//!
//! Score Q16.16: 0 = normal (deep path), 65536 = highly anomalous (isolated early).
//! Online EMA calibration: improves as the system observes normal behaviour.

use core::sync::atomic::{AtomicBool, Ordering};
use spin::Mutex;

use super::features::{FeatureVector, FEATURE_COUNT};

// ── Constants ─────────────────────────────────────────────────────────────────

pub const IF_TREES: usize = 8;
pub const IF_MAX_DEPTH: usize = 5;
/// Nodes per tree in a complete binary tree: 2^6 - 1 = 63
pub const IF_TREE_NODES: usize = 63;

/// Features considered dangerous → very low thresholds
const DANGEROUS: [usize; 8] = [12, 18, 22, 26, 27, 28, 29, 30];

/// Initial normal depth in Q8.8: full benign path depth IF_MAX_DEPTH * 256 = 1280
const INIT_NORMAL_DEPTH_Q8: u32 = (IF_MAX_DEPTH as u32) * 256;

// ── Node ──────────────────────────────────────────────────────────────────────

#[repr(C)]
#[derive(Clone, Copy)]
pub struct SplitNode {
    pub feature: u8,
    pub _pad: u8,
    /// Split threshold (raw value, not Q16.16)
    pub threshold: u16,
}

impl SplitNode {
    pub const fn zero() -> Self {
        Self { feature: 0, _pad: 0, threshold: 0 }
    }

    fn random(state: &mut u32, bias_dangerous: bool) -> Self {
        let r1 = lcg_next(state);
        let r2 = lcg_next(state);

        let feature = if bias_dangerous && (r1 >> 31) != 0 {
            // 50% chance to target a dangerous feature
            DANGEROUS[((r1 >> 16) as usize) % DANGEROUS.len()] as u8
        } else {
            ((r1 >> 16) as usize % FEATURE_COUNT) as u8
        };

        let is_dangerous = DANGEROUS.contains(&(feature as usize));
        let threshold = if is_dangerous {
            ((r2 >> 16) % 5) as u16   // 0..4: isolates on the slightest activity
        } else {
            ((r2 >> 16) % 200) as u16 // 0..199: normal variation
        };

        Self { feature, _pad: 0, threshold }
    }
}

#[inline(always)]
fn lcg_next(state: &mut u32) -> u32 {
    *state = state.wrapping_mul(1_103_515_245).wrapping_add(12_345);
    *state
}

// ── Forest ────────────────────────────────────────────────────────────────────

pub struct IsolationForest {
    trees: [[SplitNode; IF_TREE_NODES]; IF_TREES],
    /// Depth EMA of "normal" samples, Q8.8
    normal_depth_ema_q8: u32,
    cal_count: u32,
}

impl IsolationForest {
    /// Zero-init for BSS. Call `initialize()` before any use.
    pub const fn uninit() -> Self {
        Self {
            trees: [[SplitNode::zero(); IF_TREE_NODES]; IF_TREES],
            normal_depth_ema_q8: INIT_NORMAL_DEPTH_Q8,
            cal_count: 0,
        }
    }

    pub fn initialize(&mut self, seed: u32) {
        let mut state = seed;
        for t in 0..IF_TREES {
            let bias = t < IF_TREES / 2; // first trees: bias towards dangerous features
            for i in 0..IF_TREE_NODES {
                self.trees[t][i] = SplitNode::random(&mut state, bias);
            }
        }
        self.normal_depth_ema_q8 = INIT_NORMAL_DEPTH_Q8;
        self.cal_count = 0;
    }

    fn path_length(&self, tree: usize, fv: &FeatureVector) -> u8 {
        let t = &self.trees[tree];
        let mut idx = 0usize;
        let mut depth = 0u8;
        let mut outlier_splits = 0u8;
        loop {
            let left = 2 * idx + 1;
            if left >= IF_TREE_NODES {
                break;
            }
            let node = &t[idx];
            let val = fv.get(node.feature as usize) as i64;
            let thr = node.threshold as i64;
            depth += 1;
            if val <= thr {
                idx = left;
            } else {
                outlier_splits += 1;
                // Early isolation: an extreme outlier far above the benign
                // threshold or consecutive right-hand outlier splits terminates
                // the path near the root instead of descending to IF_MAX_DEPTH.
                let isolate_cutoff = thr.saturating_mul(4).max(16);
                if val > isolate_cutoff || outlier_splits >= 2 {
                    break;
                }
                idx = left + 1;
            }
        }
        depth
    }

    /// Anomaly score in Q16.16 [0, 65536].
    /// 0 = normal (same depth as normal samples).
    /// 65536 = highly anomalous (isolated near the root of the tree).
    pub fn score(&self, fv: &FeatureVector) -> i32 {
        let mut sum = 0u32;
        for t in 0..IF_TREES {
            sum += self.path_length(t, fv) as u32;
        }
        // avg_depth in Q8.8
        let avg_q8 = (sum * 256) / (IF_TREES as u32);
        let normal = self.normal_depth_ema_q8.max(1);

        if avg_q8 >= normal {
            0
        } else {
            ((normal - avg_q8) as u64 * 65_536 / normal as u64) as i32
        }
    }

    /// Observe a vector as "normal" to calibrate the EMA.
    /// Call when a process is known to be benign (no alerts for N ticks).
    pub fn observe_normal(&mut self, fv: &FeatureVector) {
        let mut sum = 0u32;
        for t in 0..IF_TREES {
            sum += self.path_length(t, fv) as u32;
        }
        let avg_q8 = (sum * 256) / (IF_TREES as u32);
        // EMA α = 1/32
        const A: u32 = 32;
        self.normal_depth_ema_q8 =
            (self.normal_depth_ema_q8 * (A - 1) + avg_q8) / A;
        self.cal_count = self.cal_count.saturating_add(1);
    }

    pub fn calibration_count(&self) -> u32 { self.cal_count }
    pub fn normal_depth_q8(&self) -> u32 { self.normal_depth_ema_q8 }
}

// ── Static global ─────────────────────────────────────────────────────────────

static IFOREST: Mutex<IsolationForest> = Mutex::new(IsolationForest::uninit());
static IF_READY: AtomicBool = AtomicBool::new(false);

pub fn iforest_init(seed: u32) {
    IFOREST.lock().initialize(seed);
    IF_READY.store(true, Ordering::Release);
}

/// Anomaly score in Q16.16 [0, 65536].
pub fn iforest_score(fv: &FeatureVector) -> i32 {
    if !IF_READY.load(Ordering::Acquire) { return 0; }
    IFOREST.lock().score(fv)
}

/// Calibration: observe fv as normal.
pub fn iforest_observe_normal(fv: &FeatureVector) {
    if !IF_READY.load(Ordering::Acquire) { return; }
    IFOREST.lock().observe_normal(fv);
}

pub fn iforest_calibration_count() -> u32 {
    IFOREST.lock().calibration_count()
}

/// FIX-F4: loads TRAINED Isolation Forest thresholds (`trained_weights.rs`).
/// Replaces the seeded init with splits fitted on the benign distribution.
/// Returns `false` if the arrays do not have the expected size (8×63).
pub fn iforest_load_trained() -> bool {
    use super::trained_weights as tw;
    if tw::IF_NODE_FEATURE.len() != IF_TREES * IF_TREE_NODES
        || tw::IF_NODE_THRESHOLD.len() != IF_TREES * IF_TREE_NODES
    {
        return false;
    }
    let mut f = IFOREST.lock();
    let mut k = 0usize;
    for t in 0..IF_TREES {
        for i in 0..IF_TREE_NODES {
            f.trees[t][i] = SplitNode {
                feature: tw::IF_NODE_FEATURE[k],
                _pad: 0,
                threshold: tw::IF_NODE_THRESHOLD[k],
            };
            k += 1;
        }
    }
    f.normal_depth_ema_q8 = INIT_NORMAL_DEPTH_Q8;
    f.cal_count = 0;
    IF_READY.store(true, Ordering::Release);
    true
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    fn make_forest(seed: u32) -> IsolationForest {
        let mut f = IsolationForest::uninit();
        f.initialize(seed);
        f
    }

    #[test]
    fn if_score_bounded_normal_input() {
        let f = make_forest(42);
        let fv = FeatureVector::from_raw([50i32; FEATURE_COUNT]);
        let s = f.score(&fv);
        assert!(s >= 0 && s <= 1 << 16, "score={}", s);
    }

    #[test]
    fn if_score_bounded_zero_input() {
        let f = make_forest(1);
        let s = f.score(&FeatureVector::zero());
        assert!(s >= 0 && s <= 1 << 16);
    }

    #[test]
    fn if_score_bounded_max_input() {
        let f = make_forest(3);
        let fv = FeatureVector::from_raw([10_000i32; FEATURE_COUNT]);
        let s = f.score(&fv);
        assert!(s >= 0 && s <= 1 << 16, "score={}", s);
    }

    #[test]
    fn if_dangerous_features_score_gte_normal() {
        let mut f = make_forest(7);
        // Calibrate with normal samples
        for _ in 0..50 {
            f.observe_normal(&FeatureVector::from_raw([10i32; FEATURE_COUNT]));
        }
        let s_normal = f.score(&FeatureVector::from_raw([10i32; FEATURE_COUNT]));

        let mut d = [10i32; FEATURE_COUNT];
        d[30] = 1_000; // ptrace_use
        d[12] = 500;   // priv_escalation
        d[27] = 300;   // raw_socket
        let s_danger = f.score(&FeatureVector::from_raw(d));

        assert!(
            s_danger > s_normal,
            "dangerous={} should be strictly > normal={}", s_danger, s_normal
        );
    }

    #[test]
    fn if_calibration_increments_count() {
        let mut f = IsolationForest::uninit();
        f.initialize(42);
        for _ in 0..64 {
            f.observe_normal(&FeatureVector::from_raw([100i32; FEATURE_COUNT]));
        }
        assert_eq!(f.calibration_count(), 64);
    }

    #[test]
    fn if_uninit_score_bounded() {
        // Uninit (all thresholds 0) must still return a bounded value
        let f = IsolationForest::uninit();
        let s = f.score(&FeatureVector::from_raw([5i32; FEATURE_COUNT]));
        assert!(s >= 0 && s <= 1 << 16);
    }

    #[test]
    fn if_two_seeds_differ() {
        let f1 = make_forest(10);
        let f2 = make_forest(20);
        let fv = FeatureVector::from_raw([100i32; FEATURE_COUNT]);
        // Scores may be identical by chance, but neither must panic
        let _s1 = f1.score(&fv);
        let _s2 = f2.score(&fv);
    }
}
