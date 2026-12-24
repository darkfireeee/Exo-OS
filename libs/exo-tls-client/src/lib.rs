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
mod server;
mod session;
mod tcp;

#[cfg(test)]
mod server_tests;
#[cfg(test)]
mod tests;

pub use client::{client_config, client_config_with, exchange, server_verifier, Error, Summary, Transport};
pub use roots::{load_signed_roots, parse_pem_certs, parse_pem_roots, RootsError};
pub use roots_pubkey::TLS_ROOTS_PUBLIC_KEY;
pub use server::{
    ed25519_spki, serve_one, server_config, server_config_with, ServeSummary, TlsSigner,
    ED25519_SPKI_PREFIX, MAX_REQUEST,
};
pub use session::{dns_tcp_frame_len, ClientSession, MAX_PENDING};
pub use tcp::{ExoTcp, ExoTcpListener};

pub use rustls;
