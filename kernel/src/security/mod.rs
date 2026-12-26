//! Security module — Exo-OS security subsystem root (v6).
//!
//! RULE SEC-INIT-01: No subsystem must be used prior to `security_init()`.
//! RULE SEC-INIT-02: `integrity_check::integrity_init()` runs first before IRQs.

pub mod access_control;
pub mod activity;
pub mod audit;
pub mod capability;
pub mod crypto;
pub mod exoargos;
pub mod exocage;
pub mod exokairos;
pub mod exoledger;
pub mod exonmi;
pub mod exoseal;
pub mod exoveil;
pub mod integrity_check;
pub mod ipc_policy;
mod lifecycle;
pub mod shield_feed;
pub mod stack_protector;
pub mod zero_trust;

use core::sync::atomic::{AtomicBool, Ordering};

/// Atomic flag set to `true` at the end of `security_init()` (BOOT-SEC / CVE-EXO-001).
pub static SECURITY_READY: AtomicBool = AtomicBool::new(false);

/// Returns `true` if `security_init()` has completed.
#[inline]
pub fn is_security_ready() -> bool {
    SECURITY_READY.load(Ordering::Acquire)
}

pub use audit::audit_init;
pub use capability::{
    CapObjectType, CapToken, Rights,
    CAP_TOKEN_WIRE_SIZE,
};
pub use crypto::{crypto_init, rng_fill};
pub use exocage::{
    enable_cet_for_thread, is_cet_global_enabled,
};
pub use integrity_check::{
    check_chain_of_trust, integrity_init,
    is_chain_verified, start_integrity_monitor};

pub use ipc_policy::{
    can_inject_src_pid, check_direct_ipc, console_user,
    may_take_a_place, service_class_of, unregister_service, IpcPolicyResult, ServiceClass,
};
pub use lifecycle::security_init;
