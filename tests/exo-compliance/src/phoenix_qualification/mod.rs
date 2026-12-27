//! ExoPhoenix Indisputable Qualification Suite (`F1`–`F9`, Plan `P5`–`P8`).
//!
//! Invoked via:
//! - `/bin/exo-compliance-runner --phoenix-qual [--suite faults|smp-cold|gi05|all] [--exit-qemu]`
//! - `/bin/exo-compliance-runner --qual-helper sleep-victim`

mod data;
mod devices;
mod outside;
mod run;
mod takeover;

pub use outside::run_net_vtd_e2e;
pub use run::{run_phoenix_qualification, run_qual_helper};

const SELF_BIN: &str = "/bin/exo-compliance-runner";
