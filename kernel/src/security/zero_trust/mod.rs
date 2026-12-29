// kernel/src/security/zero_trust/mod.rs

//! # security/zero_trust — Never trust, always verify
//!
//! - `verify.rs`: whether a process may make a call at all;
//! - `labels.rs`: the levels of what a call touches (Bell-LaPadula and Biba), see `syscall/fs_bridge/rights.rs`;
//! - `process_state.rs`: what each process has given up, or lost.

pub mod context;
pub mod labels;
pub mod process_state;
pub mod promises;
pub mod verify;

pub use context::{restriction_flags, TrustLevel};
pub use labels::{ConfidentialityLevel, IntegrityLevel, SecurityLabel};
pub use process_state::{
    awaits_a_look, clear_process_restrictions, inherit_restrictions,
    pledge_promises_to_restrictions, process_restrictions, quarantine_process,
    record_pledge_restrictions, release_process_quarantine, take_back_restrictions, to_be_kept,
    trust_for_pid,
};
pub use verify::verify_syscall;
