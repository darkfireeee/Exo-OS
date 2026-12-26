//! # security/capability — Capability Subsystem Root (Exo-OS Layer 2b)
//!
//! RULE CAP-01: `security/capability/` is the unique source of truth for capabilities.
//! Implementation of kernel/service capability issuance and syscall wrappers lives
//! in `service_tokens.rs`.

pub mod rights;
pub mod files;
pub mod places;
pub mod questions;
pub mod service_tokens;
pub mod table;
pub mod token;
pub mod verify;
#[cfg(test)]
mod tests;

pub use rights::Rights;
pub use service_tokens::{
    check_token, check_token_owner, create, init_capability_subsystem, mint_kernel_ipc_token, revoke_handle, revoke_handle_by_caller, KernelCapError};

#[cfg(feature = "phoenix-fault-injection")]
pub use service_tokens::{mint_phoenix_fault_inject_token, verify_phoenix_fault_inject_token};
pub use table::CapTable;
pub use token::{
    CapObjectType, CapToken, ObjectId, CAP_TOKEN_WIRE_SIZE};

pub use verify::verify;
