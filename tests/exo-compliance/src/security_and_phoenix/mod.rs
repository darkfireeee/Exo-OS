//! Adversarial Security Audit Suite (`S1`–`S6`) & ExoPhoenix 3-Strata O(1) Benchmark (`Cas A` / `Cas B`).
//!
//! Invoked via:
//! - `/bin/exo-compliance-runner --security-audit [PART/PARTS] [--exit-qemu]`
//! - `/bin/exo-compliance-runner --phoenix-bench-a`
//! - `/bin/exo-compliance-runner --phoenix-bench-b`

mod audit;
mod channels;
mod exec;
mod files;
mod helper;
mod phoenix;
mod pressure;
mod servers;
mod shield;

pub use audit::run_security_audit;
pub use helper::run_security_helper;
pub use phoenix::run_phoenix_bench;
pub(crate) use pressure::free_memory;
pub(crate) use shield::in_quarantine;

const SELF_BIN: &str = "/bin/exo-compliance-runner";
