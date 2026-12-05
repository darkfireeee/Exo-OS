//! ExoShield machine-learning module — hybrid NGAV architecture.
//!
//! Components:
//!   - `mlp`      : Deep MLP 32→128→64→4 (supervised classifier, Q16.16)
//!   - `iforest`  : 8-tree Isolation Forest (unsupervised zero-day detection)
//!   - `markov`   : Order-2 Markov chain over EventType (anomalous sequences)
//!   - `ensemble` : Weighted fusion MLP(0.45)+IF(0.35)+Markov(0.20) → score+class
//!
//! The original 32→16 perceptron and InferenceEngine are preserved for the
//! model update protocol (ModelUpdateManager/rollback).

pub mod ensemble;
pub mod features;
pub mod iforest;
pub mod inference;
pub mod markov;
pub mod mlp;
pub mod model;
pub mod trained_weights;
pub mod update;

// ── Original re-exports (compatibility) ───────────────────────────────────────

pub use features::{FeatureExtractor, FeatureVector};
pub use inference::{Classification, ConfidenceScore, InferenceEngine};
pub use model::{ActivationFn, InferenceResult, ModelWeights, WeightMatrix};
pub use update::{ModelUpdate, ModelUpdateManager, ModelVersion, UpdateStatus};

// ── Ensemble re-exports (new) ─────────────────────────────────────────────────

pub use ensemble::{ensemble_classify, ensemble_init, ensemble_is_ready, EnsembleResult};
pub use iforest::{
    iforest_calibration_count, iforest_init, iforest_observe_normal, iforest_score,
};
pub use markov::{markov_clear_pid, markov_init, markov_observe, markov_total_events};
pub use mlp::{mlp_infer, mlp_init, mlp_update_weights, mlp_version, MlpWeights};
