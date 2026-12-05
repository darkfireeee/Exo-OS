//! # Behavioral Module — Process behavioral analysis
//!
//! Main module for behavioral analysis:
//! - `anomaly`: anomaly detection with baselines and deviation scores
//! - `heuristic`: heuristic analysis with rules and scoring
//! - `profiler`: process profiling (syscalls, memory, network, IPC)
//! - `sequence`: behavioral sequence analysis (state machine)

pub mod anomaly;
pub mod heuristic;
pub mod profiler;
pub mod sequence;

/// Initializes all behavioral submodules.
pub fn behavioral_init() {
    anomaly::anomaly_init();
    heuristic::heuristic_init();
    profiler::profiler_init();
    sequence::sequence_init();
}
