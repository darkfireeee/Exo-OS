//! `exo-tls-client` — TLS client library for Exo-OS Ring 3 applications.
//!
//! Network/TLS plan, phase 2. It drives rustls' unbuffered API (no `std::io`)
//! over any [`Transport`]; [`ExoTcp`] is the Exo-OS TCP socket transport.
//! Crypto comes from `exo-tls-provider` (RustCrypto), time from `CLOCK_REALTIME`.
//!
//! TLS runs in the application, not in the network Engine: the V5
//! `NameBoundTls` profile has the application validate the certificate and name.

#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;

mod client;
mod roots;
mod roots_pubkey;
mod tcp;

#[cfg(test)]
mod tests;

pub use client::{client_config, exchange, Error, Summary, Transport};
pub use roots::{load_signed_roots, parse_pem_roots, RootsError};
pub use roots_pubkey::TLS_ROOTS_PUBLIC_KEY;
pub use tcp::ExoTcp;

pub use rustls;
