//! # arch/x86_64/time/calibration — TSC Calibration Module Root
//!
//! Wiring & re-exports for the TSC calibration fallback chain (`chain.rs`),
//! CPUID nominal discovery (`cpuid_nominal.rs`), validation (`validation.rs`),
//! and hardware window sampling (`window.rs`).

pub mod chain;
pub mod cpuid_nominal;
pub mod validation;
pub mod window;

pub use chain::calibrate_tsc;
