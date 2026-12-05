//! at_rest.rs — ExoFS encryption-at-rest (FIX-F1).
//!
//! ## Architecture (extensible — best for the project and future)
//!
//! ```text
//!   KekSource (passphrase | TPM | SecureBoot)
//!        |  derive_kek()
//!        v
//!   KEK --wrap/unwrap (XChaCha20-Poly1305 AEAD)--> Volume Key (VK, random)
//!        stored wrapped in the superblock (_pad1)
//!        v  install on mount: volume_secret::set_volume_key(VK)
//!   VK --derive_key(VK, blob_id)--> blob key
//!        + nonce = BLAKE3(blob_id || offset)
//!        v  xor_block() (XChaCha20 stream, length-preserving)
//!   Encrypted blob on disk
//! ```
//!
//! ## Design choices
//!
//! - **Abstract KEK provider**: today `Passphrase` (Argon2id, no hardware);
//!   `TpmSealed` / `SecureBootSealed` are documented **extension points**
//!   (returning `NotSupported` while no driver exists — HONEST failure,
//!   never false security). Full TPM (TIS + PCR policy) can plug in here
//!   without touching the rest.
//! - **Length-preserving stream encryption** at blob level: no tag expansion
//!   -> **no disk format migration**. Safe because ExoFS blobs are
//!   **immutable and content-addressed**: a (key, nonce) pair only encrypts
//!   a single plaintext. Integrity remains ensured by the blob BLAKE3 checksum.
//! - **Gated**: without an installed volume key, everything is inactive (cleartext
//!   path unchanged) — zero regression on unencrypted volumes.

use super::entropy::ENTROPY_POOL;
use super::volume_secret;
use crate::fs::exofs::core::types::BlobId;
use crate::fs::exofs::core::{ExofsError, ExofsResult};

// FIX-F1: all crypto is delegated to the **shared** crate `exo-fscrypt`
// (single source of truth kernel<->mkfs). No local crypto primitives here.

/// Maps an `exo-fscrypt` error to `ExofsError`.
fn map_fscrypt(e: exo_fscrypt::FsCryptError) -> ExofsError {
    match e {
        exo_fscrypt::FsCryptError::EmptyPassphrase => ExofsError::InvalidArgument,
        exo_fscrypt::FsCryptError::KdfFailure => ExofsError::InternalError,
        exo_fscrypt::FsCryptError::BadFormat => ExofsError::InvalidMagic,
        exo_fscrypt::FsCryptError::AuthFailed => ExofsError::PermissionDenied,
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// KEK provider
// ─────────────────────────────────────────────────────────────────────────────

/// Source of the KEK (Key Encryption Key) protecting the volume key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum KekSource {
    /// KEK = Argon2id(passphrase, salt). No hardware required. **Implemented.**
    Passphrase = 0,
    /// KEK unsealed from a TPM against a PCR policy. **Extension point.**
    TpmSealed = 1,
    /// KEK derived from a sealed Secure Boot measurement. **Extension point.**
    SecureBootSealed = 2,
}

impl KekSource {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::Passphrase),
            1 => Some(Self::TpmSealed),
            2 => Some(Self::SecureBootSealed),
            _ => None,
        }
    }
}

/// Derives the 32-byte KEK from the configured source.
///
/// - `Passphrase`: Argon2id (S-16 parameters) over `(material, salt)`.
/// - `TpmSealed` / `SecureBootSealed`: return `NotSupported` until a TPM driver
///   / sealing mechanism is wired up (honest failure).
pub fn derive_kek(source: KekSource, material: &[u8], salt: &[u8; 32]) -> ExofsResult<[u8; 32]> {
    match source {
        KekSource::Passphrase => exo_fscrypt::derive_kek(material, salt).map_err(map_fscrypt),
        KekSource::TpmSealed | KekSource::SecureBootSealed => {
            // SEAM: plug TPM unsealing (PCR policy) or derivation from a
            // Secure Boot measurement here. No driver available -> REFUSAL.
            Err(ExofsError::NotSupported)
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Volume key wrap / unwrap (authenticated AEAD — stored in superblock)
// ─────────────────────────────────────────────────────────────────────────────

/// Serialized size of a wrapped volume key (`exo-fscrypt` format, 110 bytes),
/// intended for the superblock (`_pad1[272]`).
pub const WRAPPED_VK_LEN: usize = exo_fscrypt::WRAPPED_VK_LEN;

/// Wraps a volume key `vk` (delegates to `exo-fscrypt`). Salt and nonce
/// are drawn from kernel entropy. `TpmSealed`/`SecureBootSealed` -> `NotSupported`.
pub fn wrap_volume_key(
    vk: &[u8; 32],
    source: KekSource,
    material: &[u8],
) -> ExofsResult<[u8; WRAPPED_VK_LEN]> {
    match source {
        KekSource::Passphrase => {
            let salt = ENTROPY_POOL.random_32();
            let nonce_full = ENTROPY_POOL.random_32();
            let mut nonce = [0u8; 24];
            nonce.copy_from_slice(&nonce_full[..24]);
            exo_fscrypt::wrap_volume_key(vk, material, &salt, &nonce).map_err(map_fscrypt)
        }
        KekSource::TpmSealed | KekSource::SecureBootSealed => Err(ExofsError::NotSupported),
    }
}

/// Unwraps a volume key (delegates to `exo-fscrypt`). Fails (AEAD auth) if the
/// passphrase is incorrect or data is tampered with.
pub fn unwrap_volume_key(wrapped: &[u8], material: &[u8]) -> ExofsResult<[u8; 32]> {
    exo_fscrypt::unwrap_volume_key(wrapped, material).map_err(map_fscrypt)
}

/// FIX-F1: **mount-time unlock** entry point. Unwraps the volume key
/// (from the superblock) with `passphrase`, then installs it globally
/// to activate blob encryption-at-rest.
///
/// To be called by the mount sequence IF `superblock.is_encrypted()`:
/// ```ignore
/// if sb.is_encrypted() {
///     if let Some(w) = sb.wrapped_volume_key() {
///         at_rest::install_volume_key_from_wrapped(&w, boot_passphrase)?;
///     }
/// }
/// ```
/// The `passphrase` source (boot parameter / TPM sealed) is the final
/// wiring step — documented in `docs/SECURITE/AUDIT-100-PERCENT.md` (F1).
pub fn install_volume_key_from_wrapped(wrapped: &[u8], passphrase: &[u8]) -> ExofsResult<()> {
    let vk = unwrap_volume_key(wrapped, passphrase)?;
    volume_secret::set_volume_key(vk);
    Ok(())
}

// ─────────────────────────────────────────────────────────────────────────────
// Block-level blob encryption (length-preserving)
// ─────────────────────────────────────────────────────────────────────────────

/// Returns a blob's encryption key (derived from volume key + BlobId),
/// or `None` if no encrypted volume is mounted (-> cleartext path, no false
/// security). This is the **gating point** for encryption-at-rest.
pub fn blob_at_rest_key(blob_id: &BlobId) -> Option<[u8; 32]> {
    let vk = volume_secret::volume_key()?;
    Some(exo_fscrypt::blob_key(&vk, &blob_id.0))
}

/// Encrypts/decrypts `buf` in place (involution) for the blob at `disk_offset`.
/// `key` comes from [`blob_at_rest_key`]. Length unchanged. Delegates to
/// `exo-fscrypt` (same code as mkfs -> consistency by construction).
#[inline]
pub fn xor_block(key: &[u8; 32], blob_id: &BlobId, disk_offset: u64, buf: &mut [u8]) {
    exo_fscrypt::xor_block(key, &blob_id.0, disk_offset, buf);
}

// ─────────────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    fn blob(b: u8) -> BlobId {
        BlobId([b; 32])
    }

    #[test]
    fn kek_passphrase_deterministic_and_salt_sensitive() {
        let salt1 = [1u8; 32];
        let salt2 = [2u8; 32];
        let k1 = derive_kek(KekSource::Passphrase, b"hunter2", &salt1).unwrap();
        let k1b = derive_kek(KekSource::Passphrase, b"hunter2", &salt1).unwrap();
        let k2 = derive_kek(KekSource::Passphrase, b"hunter2", &salt2).unwrap();
        assert_eq!(k1, k1b);
        assert_ne!(k1, k2);
    }

    #[test]
    fn kek_empty_passphrase_rejected() {
        assert!(derive_kek(KekSource::Passphrase, b"", &[0u8; 32]).is_err());
    }

    #[test]
    fn kek_tpm_and_secureboot_not_supported_yet() {
        // HONEST failure until driver exists (no false security).
        assert_eq!(
            derive_kek(KekSource::TpmSealed, b"x", &[0u8; 32]),
            Err(ExofsError::NotSupported)
        );
        assert_eq!(
            derive_kek(KekSource::SecureBootSealed, b"x", &[0u8; 32]),
            Err(ExofsError::NotSupported)
        );
    }

    #[test]
    fn volume_key_wrap_unwrap_roundtrip() {
        let vk = [0x5Au8; 32];
        let wrapped = wrap_volume_key(&vk, KekSource::Passphrase, b"correct horse").unwrap();
        let got = unwrap_volume_key(&wrapped, b"correct horse").unwrap();
        assert_eq!(got, vk);
    }

    #[test]
    fn volume_key_wrong_passphrase_fails_auth() {
        let vk = [0x5Au8; 32];
        let wrapped = wrap_volume_key(&vk, KekSource::Passphrase, b"correct").unwrap();
        assert!(unwrap_volume_key(&wrapped, b"wrong").is_err());
    }

    #[test]
    fn volume_key_tampered_ciphertext_fails_auth() {
        let vk = [0x5Au8; 32];
        let mut wrapped = wrap_volume_key(&vk, KekSource::Passphrase, b"pw").unwrap();
        wrapped[70] ^= 0xFF; // corrupt the ciphertext
        assert!(unwrap_volume_key(&wrapped, b"pw").is_err());
    }

    #[test]
    fn block_xor_roundtrip_is_identity() {
        // cfg(test): volume_secret provides a deterministic key -> blob_at_rest_key Some.
        let bid = blob(0xAB);
        let key = blob_at_rest_key(&bid).expect("clé de volume présente en test");
        let plain = b"ExoFS at-rest confidential payload, immutable blob.".to_vec();
        let mut buf = plain.clone();
        xor_block(&key, &bid, 4096, &mut buf);
        assert_ne!(buf, plain, "le chiffrement doit modifier les données");
        xor_block(&key, &bid, 4096, &mut buf); // involution
        assert_eq!(buf, plain, "decrypt doit restaurer le clair");
    }

    #[test]
    fn block_different_blobs_diverge() {
        let plain = [0xEEu8; 64];
        let ka = blob_at_rest_key(&blob(1)).unwrap();
        let kb = blob_at_rest_key(&blob(2)).unwrap();
        let mut a = plain;
        let mut b = plain;
        xor_block(&ka, &blob(1), 0, &mut a);
        xor_block(&kb, &blob(2), 0, &mut b);
        assert_ne!(a, b, "deux blobs distincts → ciphertext distinct");
    }

    #[test]
    fn block_different_offsets_diverge() {
        let bid = blob(7);
        let key = blob_at_rest_key(&bid).unwrap();
        let plain = [0x11u8; 64];
        let mut a = plain;
        let mut b = plain;
        xor_block(&key, &bid, 0, &mut a);
        xor_block(&key, &bid, 512, &mut b);
        assert_ne!(a, b, "deux offsets distincts → keystream distinct");
    }

    #[test]
    fn wrapped_vk_len_fits_superblock_reserve() {
        // Must fit in _pad1[272] of the superblock.
        assert!(WRAPPED_VK_LEN <= 272);
    }
}
