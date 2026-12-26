//! tls_server_key.rs — TLS 1.3 server identity key held inside `crypto_server` (network phase 5).
//!
//! The Ed25519 private key is generated here from hardware-seeded entropy and never leaves
//! this process: clients only get the public key (`CRYPTO_TLS_SERVER_PUBKEY`) and signatures
//! over TLS 1.3 *server* `CertificateVerify` inputs (`CRYPTO_TLS_SERVER_SIGN`, RFC 8446 §4.4.3).
//! Any other message is refused, so the key cannot be used as a generic signing oracle.
//!
//! The key is bound to the first principal that asks for it (its process, not its number) and is
//! shredded on `CRYPTO_KEY_REVOKE_OWNER` for that principal, on ExoPhoenix wake, and on restart.
//! It is a per-boot key: a certificate for it must be issued after boot (development setup).

use ed25519_dalek::{Signer, SigningKey};
use spin::Mutex;

use crate::wire::wipe_bytes;

/// RFC 8446 §4.4.3: 64 spaces, then the server context string with its NUL separator.
const CV_PAD_LEN: usize = 64;
const CV_SERVER_CONTEXT: &[u8] = b"TLS 1.3, server CertificateVerify\0";
const CV_PREFIX_LEN: usize = CV_PAD_LEN + CV_SERVER_CONTEXT.len();

/// Ed25519 public key length.
pub const SERVER_PUBKEY_LEN: usize = 32;
/// Ed25519 signature length.
pub const SERVER_SIGNATURE_LEN: usize = 64;

/// Why a server-key request was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServerKeyError {
    /// No hardware-seeded entropy was available to create the key.
    Entropy,
    /// The key exists and belongs to another principal.
    NotOwner,
    /// No key exists yet for this principal (ask for the public key first).
    NoKey,
    /// The message is not a TLS 1.3 server `CertificateVerify` input.
    NotCertificateVerify,
}

struct ServerKey {
    seed: [u8; 32],
    owner: u64,
    present: bool,
}

static SERVER_KEY: Mutex<ServerKey> = Mutex::new(ServerKey {
    seed: [0; 32],
    owner: 0,
    present: false,
});

/// Returns the server public key, creating the key for `principal` on first use.
pub fn public_key(
    principal: u64,
    get_hw_random: fn(&mut [u8]) -> bool,
) -> Result<[u8; SERVER_PUBKEY_LEN], ServerKeyError> {
    let mut key = SERVER_KEY.lock();
    if key.present {
        if key.owner != principal {
            return Err(ServerKeyError::NotOwner);
        }
    } else {
        let mut seed = [0u8; 32];
        if !get_hw_random(&mut seed) || seed.iter().all(|b| *b == 0) {
            wipe_bytes(&mut seed);
            return Err(ServerKeyError::Entropy);
        }
        key.seed = seed;
        wipe_bytes(&mut seed);
        key.owner = principal;
        key.present = true;
    }
    Ok(SigningKey::from_bytes(&key.seed).verifying_key().to_bytes())
}

/// True when `message` is exactly a TLS 1.3 server `CertificateVerify` input carrying a
/// SHA-256 or SHA-384 transcript hash.
pub fn is_server_certificate_verify(message: &[u8]) -> bool {
    let hash_len = message.len().wrapping_sub(CV_PREFIX_LEN);
    if message.len() < CV_PREFIX_LEN || !(hash_len == 32 || hash_len == 48) {
        return false;
    }
    message[..CV_PAD_LEN].iter().all(|b| *b == 0x20)
        && &message[CV_PAD_LEN..CV_PREFIX_LEN] == CV_SERVER_CONTEXT
}

/// Signs a TLS 1.3 server `CertificateVerify` input with the server key of `principal`.
pub fn sign_certificate_verify(
    principal: u64,
    message: &[u8],
) -> Result<[u8; SERVER_SIGNATURE_LEN], ServerKeyError> {
    if !is_server_certificate_verify(message) {
        return Err(ServerKeyError::NotCertificateVerify);
    }
    let key = SERVER_KEY.lock();
    if !key.present {
        return Err(ServerKeyError::NoKey);
    }
    if key.owner != principal {
        return Err(ServerKeyError::NotOwner);
    }
    Ok(SigningKey::from_bytes(&key.seed).sign(message).to_bytes())
}

/// Shreds the key if it belongs to `principal`. Returns true when a key was removed.
pub fn revoke_for_owner(principal: u64) -> bool {
    revoke_owner_if(&|owner| owner == principal)
}

/// Shreds the key if it belongs to one of these owners.
pub fn revoke_owner_if(is_theirs: &dyn Fn(u64) -> bool) -> bool {
    let mut key = SERVER_KEY.lock();
    if key.present && is_theirs(key.owner) {
        shred(&mut key);
        true
    } else {
        false
    }
}

/// Shreds the key whoever owns it (ExoPhoenix wake, server reset, tests).
pub fn revoke_all() -> bool {
    let mut key = SERVER_KEY.lock();
    let had = key.present;
    shred(&mut key);
    had
}

fn shred(key: &mut ServerKey) {
    wipe_bytes(&mut key.seed);
    key.owner = 0;
    key.present = false;
}
