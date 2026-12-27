//! Network policy file: `EXOPACT1` body, `EXOSIG01` Ed25519 footer.
//!
//! The file is compiled on the host from a text source ([`Policy::from_source`]),
//! signed with `kernel-signer sign`, staged at [`POLICY_PATH`] and verified by the
//! Arbiter against [`crate::NET_PACTS_PUBLIC_KEY`]. The resolvers the Arbiter may
//! use are part of the signed file, so they cannot be redirected by writing a
//! file on the target.

mod decide;
mod encode;
mod model;
mod source;
#[cfg(test)]
mod tests;

pub use model::{
    ARBITER_CLASS, CLASS_NAMES, Decision, MAX_ADMISSIONS_PER_PACT, MAX_PACTS, MAX_PATTERNS,
    MAX_PORTS, MAX_RESOLVERS, MAX_TIME_SERVERS, POLICY_PATH, Pact, PactKind, Policy, PolicyError,
    Requester, Resolver, Subject, TTL_CEILING_MAX, TimeServer, Transport, UNKNOWN_CLASS,
};
pub use source::parse_ip;
