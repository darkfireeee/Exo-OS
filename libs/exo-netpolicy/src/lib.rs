#![no_std]
//! `exo-netpolicy` — the pure, host-testable core of the Exo-OS network policy
//! (network/TLS plan, phase 4).
//!
//! - [`name`]: host-name normalisation and Pact name patterns.
//! - [`pacts`] (feature `alloc`, on by default): the `EXOPACT1` policy format, its text source, the Ed25519
//!   (`EXOSIG01`) signature check and the Pact decisions.
//! - [`dns`]: DNS query encoding and bounded response parsing (A + CNAME).
//! - [`admissions`]: the fixed-capacity admission table shared by the Engine
//!   (`network_server`, enforcement) and the Arbiter (`net_policy_server`, mirror).

#[cfg(feature = "alloc")]
extern crate alloc;

pub mod admissions;
pub mod dns;
pub mod name;
#[cfg(feature = "alloc")]
pub mod pacts;
mod pacts_pubkey;

pub use pacts_pubkey::NET_PACTS_PUBLIC_KEY;
