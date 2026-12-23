//! `exo-tls` — Ring 3 TLS library for Exo-OS (network/TLS plan).
//!
//! TLS runs in this library, linked into the application, never in the network
//! Engine: the V5 `NameBoundTls` Pact profile has the application validate the
//! certificate and the name.
//!
//! Phase 0 ships only the two system gates a TLS stack needs before any
//! handshake, with no TLS code and no external dependency yet:
//! - [`entropy::fill_secure`]: key material from the kernel CSPRNG, refused when
//!   it was seeded without hardware entropy (TSC fallback);
//! - [`time::unix_time_secs`]: `CLOCK_REALTIME`, refused when it is earlier than
//!   the build floor (RTC not set or reset).
//!
//! Phases 1–2 wrap them in the rustls `CryptoProvider` (`SecureRandom`) and
//! `TimeProvider` (`current_time() -> Option<UnixTime>`).

#![no_std]
#![forbid(unsafe_code)]

pub mod entropy;
pub mod time;
