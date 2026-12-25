//! Pure, host-testable parts of the network policy Arbiter (`net_policy_server`).
//!
//! - [`cache`]: bounded DNS answer cache keyed by normalised name.
//! - [`plan`]: turning a Pact decision and resolved addresses into admissions.

pub mod any_date;
pub mod cache;
pub mod plan;
