// kernel/src/security/zero_trust/mod.rs

//! Zero-Trust Security — Security policy with verification of every access.
//!
//! PRINCIPLE: "Never trust, always verify"
//! Every resource access goes through `verify::verify_access()`.

pub mod context;
pub mod labels;
pub mod policy;
pub mod process_state;
pub mod promises;
pub mod verify;

pub use context::{restriction_flags, TrustLevel};
pub use labels::{ConfidentialityLevel, IntegrityLevel, SecurityLabel};
pub use process_state::{
    awaits_a_look, clear_process_restrictions, context_for_caller, inherit_restrictions,
    pledge_promises_to_restrictions, process_restrictions, quarantine_process,
    record_pledge_restrictions, release_process_quarantine,
    trust_for_pid,
};
pub use verify::verify_syscall;
