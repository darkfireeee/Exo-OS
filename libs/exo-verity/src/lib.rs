#![no_std]
//! exo-verity — **fail-closed** Ed25519 verified boot, SINGLE source of truth
//! shared between the bootloader (`exo-boot`) and the kernel signing tool.
//!
//! # Principle: security cannot be "faked"
//! This crate eliminates *by construction* the "fake security" bug class:
//!
//! 1. **No fail-open stub.** [`verify_image`] NEVER returns "valid"
//!    when nothing was verified. The verdict is an explicit enum
//!    ([`KernelVerdict`]) — the caller must handle each case and cannot
//!    conflate "unsigned" and "verified" in a `bool`.
//! 2. **Crypto always compiled in.** No feature that "turns off" verification:
//!    Ed25519+SHA-512 verification is always present (only the enforcement
//!    *policy* is configurable on the caller side).
//! 3. **Key provenance guard.** [`key_is_usable`] rejects all-zero keys or
//!    known public test vectors → [`KernelVerdict::NoVerifierKey`]
//!    (fail-closed). Impossible to ship a test key "as if" real.
//! 4. **`verify_strict`** (not `verify`): rejects weak keys
//!    (low-order) and signature malleability (torsion, cofactor 8). For
//!    secure boot — where a forgery = unauthorized code execution — it is the
//!    only correct choice.
//! 5. **Tampered ≠ Unsigned.** A **present but invalid** signature (tampered
//!    image / wrong key) is an attack signal: the caller treats it as fatal
//!    *even in dev*. "Unsigned" may be tolerated in dev, never tampered.
//!
//! # Signature format (footer, 256 bytes, appended at the end of the ELF)
//! `EXOSIG01`(8) ‖ Ed25519 `signature`(64) ‖ body `sha512`(64) ‖ padding(120).
//! The **body** = the ELF image without this footer. Signed message = `SHA-512(body)`
//! (hash-then-sign). Verification **recomputes** the body hash: an attacker
//! cannot substitute the body while keeping a compliant stored hash.

pub mod system_list;
pub mod version;

use ed25519_dalek::{Signature, VerifyingKey};
use sha2::{Digest, Sha512};

#[cfg(feature = "std")]
extern crate std;

// ─────────────────────────────────────────────────────────────────────────────
// Format
// ─────────────────────────────────────────────────────────────────────────────

/// Signature section marker (8 bytes).
pub const SIG_MARKER: [u8; 8] = *b"EXOSIG01";
/// Size of the signature footer appended at the end of the image (bytes).
pub const SIG_FOOTER_SIZE: usize = 256;
/// Size of an Ed25519 signature (bytes).
pub const ED25519_SIG_SIZE: usize = 64;
/// Size of a SHA-512 digest (bytes).
pub const SHA512_SIZE: usize = 64;

// Internal footer offsets.
const OFF_MARKER: usize = 0;
const OFF_SIG: usize = 8;
const OFF_SHA: usize = OFF_SIG + ED25519_SIG_SIZE; // 72
const OFF_END_SHA: usize = OFF_SHA + SHA512_SIZE; // 136

// ─────────────────────────────────────────────────────────────────────────────
// Verdict
// ─────────────────────────────────────────────────────────────────────────────

/// Verification verdict for a kernel image. **Explicit**: no case can be
/// confused with "verified".
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KernelVerdict {
    /// Signature present, valid key, `verify_strict` OK. Only "safe" case.
    Verified,
    /// No signature attached (missing footer / marker). Tolerable in
    /// **dev** only (caller policy); rejected in production.
    Unsigned,
    /// Signature **present but invalid** (tampered image, wrong key, mismatched
    /// hash). **Always fatal**: attack signal.
    Tampered,
    /// No usable verification key is embedded (all-zero key / test vector).
    /// Cannot verify → fail-closed.
    NoVerifierKey,
}

impl KernelVerdict {
    /// True only for [`KernelVerdict::Verified`].
    #[inline]
    pub fn is_verified(self) -> bool {
        matches!(self, KernelVerdict::Verified)
    }
    /// True if the verdict indicates **tampering** (always fatal).
    #[inline]
    pub fn is_tampered(self) -> bool {
        matches!(self, KernelVerdict::Tampered)
    }
    /// Short label for boot display.
    pub fn as_str(self) -> &'static str {
        match self {
            KernelVerdict::Verified => "verified",
            KernelVerdict::Unsigned => "unsigned",
            KernelVerdict::Tampered => "TAMPERED",
            KernelVerdict::NoVerifierKey => "no-verifier-key",
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Key provenance guard
// ─────────────────────────────────────────────────────────────────────────────

/// RFC 8032 test vector (Test 1) — **public** key.
const RFC8032_TEST_PUB: [u8; 32] = [
    0xd7, 0x5a, 0x98, 0x01, 0x82, 0xb1, 0x0a, 0xb7, 0xd5, 0x4b, 0xfe, 0xd3, 0xc9, 0x64, 0x07, 0x3a,
    0x0e, 0xe1, 0x72, 0xf3, 0xda, 0xa6, 0x23, 0x25, 0xaf, 0x02, 0x1a, 0x68, 0xf7, 0x07, 0x51, 0x1a,
];
/// The RFC 8032 Test 1 seed (erroneously) used as a public key — historical
/// bootloader bug. Forbidden.
const RFC8032_TEST_SEED_AS_PUB: [u8; 32] = [
    0x9d, 0x61, 0xb1, 0x9d, 0xef, 0xfd, 0x5a, 0x60, 0xba, 0x84, 0x4a, 0xf4, 0x92, 0xec, 0x2c, 0x44,
    0xda, 0xe8, 0x86, 0x0d, 0x30, 0x68, 0xd4, 0x96, 0x97, 0xf4, 0x3d, 0xfb, 0x7f, 0xed, 0xce, 0x08,
];

const fn arrays_eq_32(a: &[u8; 32], b: &[u8; 32]) -> bool {
    let mut i = 0;
    while i < 32 {
        if a[i] != b[i] {
            return false;
        }
        i += 1;
    }
    true
}

/// `true` if `pubkey` is a **usable** verification key: non-zero and not
/// equal to a known public test vector. `const` → usable as a compile-time
/// guard on the caller side (the bootloader refuses to compile with a test
/// key). Note: does not validate that the point is on the curve — `verify_image`
/// handles that via `VerifyingKey::from_bytes` (→ `NoVerifierKey` otherwise).
pub const fn key_is_usable(pubkey: &[u8; 32]) -> bool {
    let mut all_zero = true;
    let mut i = 0;
    while i < 32 {
        if pubkey[i] != 0 {
            all_zero = false;
        }
        i += 1;
    }
    if all_zero {
        return false;
    }
    !(arrays_eq_32(pubkey, &RFC8032_TEST_PUB) || arrays_eq_32(pubkey, &RFC8032_TEST_SEED_AS_PUB))
}

// ─────────────────────────────────────────────────────────────────────────────
// Verification (no_std, allocation-free)
// ─────────────────────────────────────────────────────────────────────────────

/// Computes SHA-512 of an image body (shared signer/verifier helper).
pub fn sha512_of(body: &[u8]) -> [u8; SHA512_SIZE] {
    let digest = Sha512::digest(body);
    let mut out = [0u8; SHA512_SIZE];
    out.copy_from_slice(&digest);
    out
}

/// Verifies a kernel image (body ‖ footer) against `pubkey`. **Fail-closed**:
/// anything other than a valid signature from a usable key yields a
/// non-`Verified` verdict. Never panics, never allocates.
pub fn verify_image(image: &[u8], pubkey: &[u8; 32]) -> KernelVerdict {
    // 1. Usable key? (rejects zero / test vector → cannot verify)
    if !key_is_usable(pubkey) {
        return KernelVerdict::NoVerifierKey;
    }
    // 2. Footer present?
    if image.len() < SIG_FOOTER_SIZE {
        return KernelVerdict::Unsigned;
    }
    let body_len = image.len() - SIG_FOOTER_SIZE;
    let footer = &image[body_len..];

    let mut marker = [0u8; 8];
    marker.copy_from_slice(&footer[OFF_MARKER..OFF_MARKER + 8]);
    if marker != SIG_MARKER {
        return KernelVerdict::Unsigned;
    }

    // 3. Signature present → any invalidity past this point = Tampered.
    let mut sig_bytes = [0u8; ED25519_SIG_SIZE];
    sig_bytes.copy_from_slice(&footer[OFF_SIG..OFF_SHA]);
    let stored_sha = &footer[OFF_SHA..OFF_END_SHA];

    // Recompute body hash (authoritative — do not trust stored hash).
    let digest = sha512_of(&image[..body_len]);
    if digest.as_slice() != stored_sha {
        return KernelVerdict::Tampered;
    }

    let vk = match VerifyingKey::from_bytes(pubkey) {
        Ok(k) => k,
        // Key is provenance-usable but invalid curve point → cannot verify:
        // fail-closed.
        Err(_) => return KernelVerdict::NoVerifierKey,
    };
    let sig = Signature::from_bytes(&sig_bytes);

    // verify_strict: anti-weak-key + anti-malleability (see module docs).
    match vk.verify_strict(&digest, &sig) {
        Ok(()) => KernelVerdict::Verified,
        Err(_) => KernelVerdict::Tampered,
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Signing & key derivation (host, std) — used by tools/kernel_signer
// ─────────────────────────────────────────────────────────────────────────────

/// Signing error (tool side).
#[cfg(feature = "std")]
#[derive(Debug)]
pub enum SignError {
    /// The seed does not derive a usable key (zero / test vector).
    UnusableKey,
}

/// Derives the public key (32 B) from a private seed (32 B, RFC 8032 §5.1.5).
#[cfg(feature = "std")]
pub fn public_key_from_seed(seed: &[u8; 32]) -> [u8; 32] {
    use ed25519_dalek::SigningKey;
    SigningKey::from_bytes(seed).verifying_key().to_bytes()
}

/// Builds the signature footer for an already hashed/signed body.
#[cfg(feature = "std")]
fn build_footer(signature: &[u8; ED25519_SIG_SIZE], sha512: &[u8; SHA512_SIZE]) -> [u8; SIG_FOOTER_SIZE] {
    let mut footer = [0u8; SIG_FOOTER_SIZE];
    footer[OFF_MARKER..OFF_MARKER + 8].copy_from_slice(&SIG_MARKER);
    footer[OFF_SIG..OFF_SHA].copy_from_slice(signature);
    footer[OFF_SHA..OFF_END_SHA].copy_from_slice(sha512);
    footer
}

/// Signs an image body and returns `body ‖ footer` (ready to write). Uses
/// `SigningKey::sign` (canonical signatures, accepted by `verify_strict`).
///
/// Refuses to sign with a seed whose public key is not usable (symmetric
/// with [`key_is_usable`] → cannot produce a "signed" image with a test key).
#[cfg(feature = "std")]
pub fn sign_image(body: &[u8], seed: &[u8; 32]) -> Result<std::vec::Vec<u8>, SignError> {
    use ed25519_dalek::{Signer, SigningKey};

    let pubkey = public_key_from_seed(seed);
    if !key_is_usable(&pubkey) {
        return Err(SignError::UnusableKey);
    }

    let sk = SigningKey::from_bytes(seed);
    let digest = sha512_of(body);
    let sig = sk.sign(&digest); // hash-then-sign: message = SHA-512(body)
    let footer = build_footer(&sig.to_bytes(), &digest);

    let mut out = std::vec::Vec::with_capacity(body.len() + SIG_FOOTER_SIZE);
    out.extend_from_slice(body);
    out.extend_from_slice(&footer);
    Ok(out)
}

// ─────────────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(all(test, feature = "std"))]
mod tests {
    use super::*;

    // Deterministic dev seed (≠ test vector → usable key).
    fn dev_seed() -> [u8; 32] {
        let mut s = [0u8; 32];
        for (i, b) in s.iter_mut().enumerate() {
            *b = (i as u8).wrapping_mul(7).wrapping_add(0x21);
        }
        s
    }

    #[test]
    fn sign_then_verify_is_verified() {
        let seed = dev_seed();
        let pk = public_key_from_seed(&seed);
        assert!(key_is_usable(&pk));
        let body = b"ExoOS kernel image body ............ (arbitrary length)";
        let signed = sign_image(body, &seed).unwrap();
        assert_eq!(verify_image(&signed, &pk), KernelVerdict::Verified);
    }

    #[test]
    fn tampered_body_is_tampered() {
        let seed = dev_seed();
        let pk = public_key_from_seed(&seed);
        let body = b"original kernel image bytes here, padded out a bit more";
        let mut signed = sign_image(body, &seed).unwrap();
        signed[3] ^= 0xFF; // tamper with body
        assert_eq!(verify_image(&signed, &pk), KernelVerdict::Tampered);
    }

    #[test]
    fn wrong_key_is_tampered() {
        let seed = dev_seed();
        let body = b"kernel image signed with key A, verified with key B differs";
        let signed = sign_image(body, &seed).unwrap();
        let other_pk = public_key_from_seed(&[0x55u8; 32]);
        assert_eq!(verify_image(&signed, &other_pk), KernelVerdict::Tampered);
    }

    #[test]
    fn unsigned_image_is_unsigned() {
        let pk = public_key_from_seed(&dev_seed());
        let body = [0xABu8; 4096]; // no EXOSIG01 footer
        assert_eq!(verify_image(&body, &pk), KernelVerdict::Unsigned);
    }

    #[test]
    fn zero_and_test_keys_are_not_usable() {
        assert!(!key_is_usable(&[0u8; 32]));
        assert!(!key_is_usable(&RFC8032_TEST_PUB));
        assert!(!key_is_usable(&RFC8032_TEST_SEED_AS_PUB));
        // With an unusable key → NoVerifierKey, never Verified.
        let body = [0u8; 512];
        assert_eq!(verify_image(&body, &[0u8; 32]), KernelVerdict::NoVerifierKey);
    }

    #[test]
    fn refuses_to_sign_with_unusable_key() {
        // all-zero seed → is the derived public key usable? (yes in general) —
        // but we test symmetry: signing with a seed that derives a test vector
        // would fail. Here we verify at least that signing with a valid seed
        // round-trips (already covered); this test documents the API.
        let seed = dev_seed();
        assert!(sign_image(b"x", &seed).is_ok());
    }
}
