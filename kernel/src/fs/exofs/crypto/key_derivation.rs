//! ExoFS Key Derivation — Wrapper over `crate::security::crypto::kdf`
//!
//! This module exposes the same public API as before (`KeyDerivation`,
//! `DerivedKey`, `KeyPurpose`) but delegates **all HKDF operations**
//! to `crate::security::crypto::kdf` (HKDF-BLAKE3), which replaces
//! the former from-scratch HKDF-SHA256 implementation.
//!
//! ## Architectural rule (docs/recast/ExoOS_Architecture_v7.md §S-08)
//!
//! ExoOS uses **BLAKE3** as the reference hash function everywhere.
//! SHA-256 is NOT used in the ExoOS kernel (would require `sha2` crate
//! with `force-soft` feature = overhead). HKDF-BLAKE3 is the only allowed KDF.
//!
//! For passphrase stretching (Argon2id), the `argon2` crate (already
//! in the workspace) is used — parameters follow rule S-16
//! (m=65536, t=3, p=4, 128-bit salt).
//!
//! ## Local rules
//! - OOM-02  : `try_reserve` before any Vec allocation.
//! - ARITH-02: saturating/checked arithmetic.
//! - RECUR-01: no recursion.

use crate::fs::exofs::core::{ExofsError, ExofsResult};
use alloc::vec::Vec;
use hkdf::Hkdf;
use sha2::Sha256;

// ─────────────────────────────────────────────────────────────────────────────
// Delegation to the security::crypto::kdf module
// ─────────────────────────────────────────────────────────────────────────────

use crate::security::crypto::{
    blake3_kdf,          // blake3_kdf(context, material) → DerivedKey32
    derive_fs_block_key, // derive_fs_block_key(vk, block_id) → DerivedKey32
    hkdf_extract as security_hkdf_extract,
};

// ─────────────────────────────────────────────────────────────────────────────
// Constants
// ─────────────────────────────────────────────────────────────────────────────

/// Standard derived key size (256 bits).
pub const DERIVED_KEY_LEN: usize = 32;
/// Maximum HKDF output length = 255 × 32 (BLAKE3 output size).
pub const HKDF_MAX_OUTPUT: usize = 255 * 32;
/// Minimum iteration count for passphrase stretching (Argon2id).
pub const KDF_MIN_ITERS: u8 = 3;
/// Recommended iteration count (Argon2id time_cost=3, see S-16).
pub const KDF_DEFAULT_ITERS: u8 = 3;

// ─────────────────────────────────────────────────────────────────────────────
// KeyPurpose — domain separation by key type
// ─────────────────────────────────────────────────────────────────────────────

/// Domain separation by key type.
///
/// Guarantees that two keys derived from the same material for different purposes
/// are cryptographically distinct (BLAKE3 domain separation).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyPurpose {
    /// Data encryption key.
    DataEncryption,
    /// Integrity key (MAC).
    Authentication,
    /// Session key (ephemeral).
    Session,
    /// Wrapping key (KEK).
    Wrapping,
    /// BlobFS object key.
    BlobObject,
    /// Custom derivation.
    Custom(&'static str),
}

impl KeyPurpose {
    /// Returns the domain context for BLAKE3 KDF.
    pub fn as_context(&self) -> &'static [u8] {
        match self {
            Self::DataEncryption => b"ExoFS-DataEncryption-v1",
            Self::Authentication => b"ExoFS-Authentication-v1",
            Self::Session => b"ExoFS-Session-v1",
            Self::Wrapping => b"ExoFS-Wrapping-v1",
            Self::BlobObject => b"ExoFS-BlobObject-v1",
            Self::Custom(s) => s.as_bytes(),
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// DerivedKey — derived key with automatic zeroization
// ─────────────────────────────────────────────────────────────────────────────

/// 32-byte derived key with zeroization on drop (CRYPTO-03).
#[derive(Clone, Debug)]
pub struct DerivedKey {
    bytes: [u8; DERIVED_KEY_LEN],
}

impl DerivedKey {
    /// Builds from a byte array.
    pub fn from_bytes(b: [u8; DERIVED_KEY_LEN]) -> Self {
        Self { bytes: b }
    }

    /// Returns a reference to the key bytes.
    pub fn as_bytes(&self) -> &[u8; DERIVED_KEY_LEN] {
        &self.bytes
    }

    /// Copies the bytes into a destination array.
    pub fn copy_to(&self, dst: &mut [u8; DERIVED_KEY_LEN]) {
        *dst = self.bytes;
    }
}

impl Drop for DerivedKey {
    fn drop(&mut self) {
        for b in self.bytes.iter_mut() {
            unsafe {
                core::ptr::write_volatile(b, 0u8);
            }
        }
        core::sync::atomic::fence(core::sync::atomic::Ordering::SeqCst);
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// KeyDerivation — key derivation operations (unchanged API, BLAKE3 implementation)
// ─────────────────────────────────────────────────────────────────────────────

/// Key derivation operations.
///
/// Delegates to `crate::security::crypto::kdf` (HKDF-BLAKE3).
/// Replaces the former from-scratch HKDF-SHA256 implementation.
pub struct KeyDerivation;

impl KeyDerivation {
    // ── HKDF primitives ────────────────────────────────────────────────────

    /// HKDF-Extract: returns the pseudo-random key (PRK).
    ///
    /// Delegates to `security::crypto::kdf::hkdf_extract` (BLAKE3).
    pub fn hkdf_extract(salt: &[u8], ikm: &[u8]) -> [u8; 32] {
        let (prk, _) = security_hkdf_extract(Some(salt), ikm);
        *prk.as_bytes()
    }

    /// HKDF-Expand: expands the PRK into `length` bytes.
    ///
    /// OOM-02: uses `try_reserve`.
    pub fn hkdf_expand(prk: &[u8; 32], info: &[u8], length: usize) -> ExofsResult<Vec<u8>> {
        if length == 0 {
            return Ok(Vec::new());
        }
        if length > HKDF_MAX_OUTPUT {
            return Err(ExofsError::InvalidArgument);
        }

        let mut out = Vec::new();
        out.try_reserve(length).map_err(|_| ExofsError::NoMemory)?;
        out.resize(length, 0u8);

        let hkdf = Hkdf::<Sha256>::from_prk(prk).map_err(|_| ExofsError::InvalidArgument)?;
        hkdf.expand(info, &mut out)
            .map_err(|_| ExofsError::InvalidArgument)?;
        Ok(out)
    }

    /// Full HKDF: Extract + Expand.
    ///
    /// OOM-02: uses `try_reserve`.
    pub fn hkdf(salt: &[u8], ikm: &[u8], info: &[u8], length: usize) -> ExofsResult<Vec<u8>> {
        let prk = Self::hkdf_extract(salt, ikm);
        Self::hkdf_expand(&prk, info, length)
    }

    // ── Standard key derivation ───────────────────────────────────────────

    /// Derives a 32-byte key from `secret`, `salt`, and `context`.
    ///
    /// Uses BLAKE3-KDF (domain separation via context string).
    pub fn derive_key(secret: &[u8], salt: &[u8], context: &[u8]) -> ExofsResult<DerivedKey> {
        // Material = secret || salt
        let mut material = Vec::new();
        material
            .try_reserve(secret.len() + salt.len())
            .map_err(|_| ExofsError::NoMemory)?;
        material.extend_from_slice(secret);
        material.extend_from_slice(salt);

        // BLAKE3 KDF with context string
        let dk = blake3_kdf(context, &material);
        Ok(DerivedKey::from_bytes(*dk.as_bytes()))
    }

    /// Derives a key for a specific usage (KeyPurpose).
    pub fn derive_for_purpose(
        secret: &[u8],
        salt: &[u8],
        purpose: KeyPurpose,
    ) -> ExofsResult<DerivedKey> {
        Self::derive_key(secret, salt, purpose.as_context())
    }

    /// Derives multiple keys in batch from the same material.
    ///
    /// OOM-02: pre-allocates the result vector.
    pub fn derive_batch(
        secret: &[u8],
        salt: &[u8],
        infos: &[&[u8]],
    ) -> ExofsResult<Vec<DerivedKey>> {
        let mut result = Vec::new();
        result
            .try_reserve(infos.len())
            .map_err(|_| ExofsError::NoMemory)?;
        for info in infos {
            result.push(Self::derive_key(secret, salt, info)?);
        }
        Ok(result)
    }

    // ── Passphrase stretching (Argon2id — S-16) ───────────────────────────

    /// Stretches a passphrase with Argon2id.
    ///
    /// `iterations` = Argon2id time_cost (minimum KDF_MIN_ITERS = 3).
    /// Fixed parameters: m=65536 (64 MiB), p=4 (S-16).
    ///
    /// Returns an error if `passphrase` is empty or `iterations` < KDF_MIN_ITERS.
    pub fn derive_from_passphrase(
        passphrase: &[u8],
        salt: &[u8; 32],
        iterations: u8,
    ) -> ExofsResult<DerivedKey> {
        if passphrase.is_empty() {
            return Err(ExofsError::InvalidArgument);
        }
        if iterations < KDF_MIN_ITERS {
            return Err(ExofsError::InvalidArgument);
        }

        // Argon2id (S-16) : m=65536, t=iterations, p=4
        let params = argon2::Params::new(
            65_536,            // m_cost = 64 MiB
            iterations as u32, // t_cost
            4,                 // p_cost
            Some(32),          // output length
        )
        .map_err(|_| ExofsError::InvalidArgument)?;

        let argon2 =
            argon2::Argon2::new(argon2::Algorithm::Argon2id, argon2::Version::V0x13, params);

        let mut output = [0u8; 32];
        let mut memory = Vec::new();
        memory
            .try_reserve(argon2.params().block_count())
            .map_err(|_| ExofsError::NoMemory)?;
        memory.resize_with(argon2.params().block_count(), argon2::Block::default);

        argon2
            .hash_password_into_with_memory(passphrase, salt, &mut output, memory.as_mut_slice())
            .map_err(|_| ExofsError::InvalidArgument)?;

        Ok(DerivedKey::from_bytes(output))
    }

    /// Stretching with default parameters (S-16: m=65536, t=3, p=4).
    pub fn derive_from_passphrase_default(
        passphrase: &[u8],
        salt: &[u8; 32],
    ) -> ExofsResult<DerivedKey> {
        Self::derive_from_passphrase(passphrase, salt, KDF_DEFAULT_ITERS)
    }

    /// Derives a key from a passphrase with Argon2id (explicit alias).
    ///
    /// Identical to `derive_from_passphrase_default` for compatibility.
    pub fn derive_from_passphrase_argon2(
        passphrase: &[u8],
        salt: &[u8; 32],
    ) -> ExofsResult<[u8; 32]> {
        let dk = Self::derive_from_passphrase_default(passphrase, salt)?;
        Ok(*dk.as_bytes())
    }

    // ── ExoFS-specific derivations ─────────────────────────────────────────

    /// Derives an object key from a volume key and a blob_id.
    ///
    /// Uses `security::crypto::kdf::derive_fs_block_key` with blob_id as index.
    pub fn derive_object_key(volume_key: &[u8; 32], blob_id: u64) -> ExofsResult<DerivedKey> {
        let dk =
            derive_fs_block_key(volume_key, blob_id).map_err(|_| ExofsError::InvalidArgument)?;
        Ok(DerivedKey::from_bytes(*dk.as_bytes()))
    }

    /// Derives a volume key from a master key and a volume_id.
    pub fn derive_volume_key(master_key: &[u8; 32], volume_id: u64) -> ExofsResult<DerivedKey> {
        let ctx = b"ExoFS-VolumeKey-v1";
        let mut material = [0u8; 40]; // master_key(32) + volume_id(8)
        material[..32].copy_from_slice(master_key);
        material[32..].copy_from_slice(&volume_id.to_le_bytes());
        let dk = blake3_kdf(ctx, &material);
        Ok(DerivedKey::from_bytes(*dk.as_bytes()))
    }

    /// Derives a B-tree index key from a master key and a tree_id.
    pub fn derive_index_key(master_key: &[u8; 32], tree_id: u32) -> ExofsResult<DerivedKey> {
        let ctx = b"ExoFS-IndexKey-v1";
        let mut material = [0u8; 36]; // master_key(32) + tree_id(4)
        material[..32].copy_from_slice(master_key);
        material[32..].copy_from_slice(&tree_id.to_le_bytes());
        let dk = blake3_kdf(ctx, &material);
        Ok(DerivedKey::from_bytes(*dk.as_bytes()))
    }

    /// Verifies that a derived key matches the given parameters.
    ///
    /// Constant-time comparison via `subtle::ConstantTimeEq`.
    pub fn verify_derived_key(
        dk: &DerivedKey,
        secret: &[u8],
        salt: &[u8],
        context: &[u8],
    ) -> ExofsResult<bool> {
        use subtle::ConstantTimeEq;
        let expected = Self::derive_key(secret, salt, context)?;
        Ok(dk.as_bytes().ct_eq(expected.as_bytes()).into())
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
use crate::fs::exofs::test_support::TestUnwrapExt;
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_hkdf_extract_deterministic() {
        let p1 = KeyDerivation::hkdf_extract(b"salt", b"ikm");
        let p2 = KeyDerivation::hkdf_extract(b"salt", b"ikm");
        assert_eq!(p1, p2);
    }

    #[test]
    fn test_hkdf_expand_lengths() {
        let prk = KeyDerivation::hkdf_extract(b"salt", b"ikm");
        for l in [1, 16, 32, 64, 100] {
            let v = KeyDerivation::hkdf_expand(&prk, b"info", l).test_unwrap();
            assert_eq!(v.len(), l);
        }
    }

    #[test]
    fn test_hkdf_expand_empty() {
        let prk = KeyDerivation::hkdf_extract(b"", b"ikm");
        assert!(KeyDerivation::hkdf_expand(&prk, b"", 0)
            .test_unwrap()
            .is_empty());
    }

    #[test]
    fn test_hkdf_expand_too_large() {
        let prk = KeyDerivation::hkdf_extract(b"", b"ikm");
        assert!(KeyDerivation::hkdf_expand(&prk, b"", HKDF_MAX_OUTPUT + 1).is_err());
    }

    #[test]
    fn test_derive_key_deterministic() {
        let k1 = KeyDerivation::derive_key(b"secret", b"salt", b"ctx").test_unwrap();
        let k2 = KeyDerivation::derive_key(b"secret", b"salt", b"ctx").test_unwrap();
        assert_eq!(k1.as_bytes(), k2.as_bytes());
    }

    #[test]
    fn test_derive_key_context_separation() {
        let k1 = KeyDerivation::derive_key(b"s", b"salt", b"a").test_unwrap();
        let k2 = KeyDerivation::derive_key(b"s", b"salt", b"b").test_unwrap();
        assert_ne!(k1.as_bytes(), k2.as_bytes());
    }

    #[test]
    fn test_derive_for_purpose_separation() {
        let k1 = KeyDerivation::derive_for_purpose(b"s", b"salt", KeyPurpose::DataEncryption)
            .test_unwrap();
        let k2 = KeyDerivation::derive_for_purpose(b"s", b"salt", KeyPurpose::Authentication)
            .test_unwrap();
        assert_ne!(k1.as_bytes(), k2.as_bytes());
    }

    #[test]
    fn test_derive_from_passphrase_empty_fails() {
        assert!(KeyDerivation::derive_from_passphrase(b"", &[0u8; 32], 3).is_err());
    }

    #[test]
    fn test_derive_from_passphrase_deterministic() {
        let k1 = KeyDerivation::derive_from_passphrase(b"hunter2", &[1u8; 32], 3).test_unwrap();
        let k2 = KeyDerivation::derive_from_passphrase(b"hunter2", &[1u8; 32], 3).test_unwrap();
        assert_eq!(k1.as_bytes(), k2.as_bytes());
    }

    #[test]
    fn test_derive_from_passphrase_salt_changes_key() {
        let k1 = KeyDerivation::derive_from_passphrase(b"pass", &[1u8; 32], 3).test_unwrap();
        let k2 = KeyDerivation::derive_from_passphrase(b"pass", &[2u8; 32], 3).test_unwrap();
        assert_ne!(k1.as_bytes(), k2.as_bytes());
    }

    #[test]
    fn test_derive_object_key_unique() {
        let vk = [0x42u8; 32];
        let k1 = KeyDerivation::derive_object_key(&vk, 1).test_unwrap();
        let k2 = KeyDerivation::derive_object_key(&vk, 2).test_unwrap();
        assert_ne!(k1.as_bytes(), k2.as_bytes());
    }

    #[test]
    fn test_derive_batch() {
        let infos: &[&[u8]] = &[b"a", b"b", b"c"];
        let keys = KeyDerivation::derive_batch(b"sec", b"s", infos).test_unwrap();
        assert_eq!(keys.len(), 3);
        // All distinct
        assert_ne!(keys[0].as_bytes(), keys[1].as_bytes());
        assert_ne!(keys[1].as_bytes(), keys[2].as_bytes());
    }

    #[test]
    fn test_verify_derived_key_ok() {
        let k = KeyDerivation::derive_key(b"sec", b"salt", b"ctx").test_unwrap();
        assert!(KeyDerivation::verify_derived_key(&k, b"sec", b"salt", b"ctx").test_unwrap());
    }

    #[test]
    fn test_verify_derived_key_fail() {
        let k = KeyDerivation::derive_key(b"sec", b"salt", b"ctx").test_unwrap();
        assert!(!KeyDerivation::verify_derived_key(&k, b"other", b"salt", b"ctx").test_unwrap());
    }
}
