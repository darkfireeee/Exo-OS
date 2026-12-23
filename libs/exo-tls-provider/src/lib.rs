//! `exo-tls-provider` — rustls `CryptoProvider` and `TimeProvider` for Exo-OS.
//!
//! Network/TLS plan, phase 1. Every primitive comes from a RustCrypto crate
//! (rule SRV-CRYPTO-01: primitives from crates, never hand-written). The glue is
//! modelled on the rustls `provider-example` crate (Apache-2.0 OR ISC OR MIT).
//!
//! Scope (client side):
//! - TLS 1.3: AES-128-GCM-SHA256, AES-256-GCM-SHA384, CHACHA20-POLY1305-SHA256;
//! - TLS 1.2: ECDHE-{ECDSA,RSA}-CHACHA20-POLY1305-SHA256 (no AES-GCM 1.2 suite yet);
//! - key exchange: X25519, secp256r1;
//! - certificate signatures (verification only): ECDSA P-256/SHA-256,
//!   P-384/SHA-384, Ed25519, RSA PKCS#1 v1.5 and PSS with SHA-256/384/512.
//!
//! Randomness comes from [`exo_tls::entropy::fill_secure`] (fails closed on a
//! TSC-fallback seed) and time from [`exo_tls::time::unix_time_secs`]. Server
//! private keys are not handled here: phase 5 keeps them in `crypto_server`.

#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;

use alloc::sync::Arc;

use rustls::crypto::{CryptoProvider, GetRandomFailed, KeyProvider, SecureRandom};
use rustls::pki_types::{PrivateKeyDer, UnixTime};
use rustls::time_provider::TimeProvider;

mod aead;
mod hash;
mod hmac;
mod kx;
mod rng;
mod suites;
mod verify;

#[cfg(test)]
mod tests;

pub use suites::{
    ALL_CIPHER_SUITES, TLS13_AES_128_GCM_SHA256, TLS13_AES_256_GCM_SHA384,
    TLS13_CHACHA20_POLY1305_SHA256, TLS_ECDHE_ECDSA_WITH_CHACHA20_POLY1305_SHA256,
    TLS_ECDHE_RSA_WITH_CHACHA20_POLY1305_SHA256,
};

/// The Exo-OS crypto provider: all suites, groups and verification algorithms above.
pub fn provider() -> CryptoProvider {
    CryptoProvider {
        cipher_suites: ALL_CIPHER_SUITES.to_vec(),
        kx_groups: kx::ALL_KX_GROUPS.to_vec(),
        signature_verification_algorithms: verify::ALGORITHMS,
        secure_random: &ExoRandom,
        key_provider: &NoServerKeys,
    }
}

/// `SecureRandom` backed by the kernel CSPRNG with `GRND_EXO_REQUIRE_HW`.
#[derive(Debug)]
pub struct ExoRandom;

impl SecureRandom for ExoRandom {
    fn fill(&self, bytes: &mut [u8]) -> Result<(), GetRandomFailed> {
        rng::fill(bytes)
    }
}

/// Phase 1 is client-only: loading a private key is refused explicitly.
#[derive(Debug)]
struct NoServerKeys;

impl KeyProvider for NoServerKeys {
    fn load_private_key(
        &self,
        _key_der: PrivateKeyDer<'static>,
    ) -> Result<Arc<dyn rustls::sign::SigningKey>, rustls::Error> {
        Err(rustls::Error::General(alloc::string::String::from(
            "exo-tls-provider: private keys stay in crypto_server (TLS plan phase 5)",
        )))
    }
}

/// `TimeProvider` reading `CLOCK_REALTIME` through [`exo_tls::time::unix_time_secs`].
///
/// A clock earlier than the build floor yields `None`, which makes rustls fail
/// the handshake instead of validating certificates against a wrong date.
#[derive(Debug)]
pub struct ExoTimeProvider;

impl TimeProvider for ExoTimeProvider {
    fn current_time(&self) -> Option<UnixTime> {
        exo_tls::time::unix_time_secs()
            .ok()
            .map(|secs| UnixTime::since_unix_epoch(core::time::Duration::from_secs(secs)))
    }
}
