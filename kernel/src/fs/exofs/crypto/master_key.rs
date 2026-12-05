//! ExoFS Master Key — root of the cryptographic hierarchy.
//!
//! The `MasterKey` is the root key from which all other keys
//! (volume, object, session) are derived. It must be protected with
//! the highest security level and never stored in plaintext.
//!
//! # Lifecycle
//! 1. Generate via `MasterKey::generate()` (hardware entropy).
//! 2. Protect via `MasterKey::wrap_with_passphrase()`.
//! 3. Restore via `MasterKey::unwrap_from_passphrase()`.
//! 4. Use via `MasterKey::derive_*()`.
//! 5. Automatic zeroize on drop.
//!
//! OOM-02 / ARITH-02 / RECUR-01 compliant.

use super::entropy::ENTROPY_POOL;
use super::key_derivation::KeyDerivation;
use super::xchacha20::{Nonce, Tag, XChaCha20Key, XChaCha20Poly1305};
use crate::fs::exofs::core::{ExofsError, ExofsResult};

// ─────────────────────────────────────────────────────────────────────────────
// Constants
// ─────────────────────────────────────────────────────────────────────────────

/// ExoFS magic for master key wrappers.
pub const MASTER_KEY_MAGIC: u32 = 0xEF_4B_4D_53; // "EFKMS"
/// Size of a master key (256 bits).
pub const MASTER_KEY_LEN: usize = 32;
/// Serialized size of the WrappedMasterKey structure.
pub const WRAPPED_MASTER_KEY_SIZE: usize = 4   // magic
  + 8   // key_id
  + 32  // salt (Argon2id)
  + 24  // XChaCha20 nonce
  + 32  // ciphertext (XChaCha20-Poly1305)
  + 16; // AEAD tag (128 bits)

/// Wrapper protocol version.
pub const WRAPPING_VERSION: u8 = 1;

// ─────────────────────────────────────────────────────────────────────────────
// Types
// ─────────────────────────────────────────────────────────────────────────────

/// Unique identifier of a master key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct MasterKeyId(pub u64);

impl MasterKeyId {
    /// Generates an identifier from system entropy.
    pub fn generate() -> Self {
        Self(ENTROPY_POOL.random_u64())
    }
}

impl core::fmt::Display for MasterKeyId {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "MasterKey({:#018x})", self.0)
    }
}

/// Master key (zeroize on drop).
///
/// 256 bits of entropy identified by a `MasterKeyId`.
/// All key derivations must use this key as IKM.
pub struct MasterKey {
    /// Key material (zeroize on drop).
    key: [u8; MASTER_KEY_LEN],
    /// Stable identifier.
    id: MasterKeyId,
}

impl core::fmt::Debug for MasterKey {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "MasterKey {{ id: {:?}, key: <redacted> }}", self.id)
    }
}

impl Drop for MasterKey {
    fn drop(&mut self) {
        self.key.iter_mut().for_each(|b| *b = 0);
    }
}

/// Wrapped master key (serialized encrypted transportable form).
#[derive(Debug, Clone)]
pub struct WrappedMasterKey {
    /// Identification magic.
    pub magic: u32,
    /// Identifier of the wrapped key.
    pub key_id: MasterKeyId,
    /// Random salt for Argon2id KEK derivation.
    pub salt: [u8; 32],
    /// XChaCha20 nonce (192 bits), random per wrap.
    pub nonce: [u8; 24],
    /// Ciphertext encrypted with XChaCha20-Poly1305 (AEAD).
    pub ciphertext: [u8; MASTER_KEY_LEN],
    /// AEAD authentication tag (128 bits) over magic||key_id (AAD) + ct.
    pub tag: [u8; 16],
}

/// Public metadata of a master key (without secret material).
#[derive(Debug, Clone)]
pub struct MasterKeyMetadata {
    pub id: MasterKeyId,
    pub created_at: u64,
    pub version: u8,
}

impl MasterKey {
    // ── Constructors ──────────────────────────────────────────────────────────

    /// Generates a new master key from hardware entropy.
    pub fn generate() -> ExofsResult<Self> {
        let raw = ENTROPY_POOL.random_bytes(MASTER_KEY_LEN)?;
        let mut key = [0u8; MASTER_KEY_LEN];
        key.copy_from_slice(&raw);
        Ok(Self {
            key,
            id: MasterKeyId::generate(),
        })
    }

    /// Generates from a provided identifier (for restoration).
    pub fn generate_with_id(id: MasterKeyId) -> ExofsResult<Self> {
        let raw = ENTROPY_POOL.random_bytes(MASTER_KEY_LEN)?;
        let mut key = [0u8; MASTER_KEY_LEN];
        key.copy_from_slice(&raw);
        Ok(Self { key, id })
    }

    /// Builds from existing bytes (key import).
    ///
    /// SECURITY: Incoming material must come from a trusted source.
    pub fn from_bytes(key_bytes: [u8; MASTER_KEY_LEN], id: MasterKeyId) -> Self {
        Self { key: key_bytes, id }
    }

    /// Derives from a passphrase + salt (initial enrollment).
    pub fn derive_from_passphrase(passphrase: &[u8], salt: &[u8; 32]) -> ExofsResult<Self> {
        let dk = KeyDerivation::derive_from_passphrase_default(passphrase, salt)?;
        let mut key = [0u8; MASTER_KEY_LEN];
        key.copy_from_slice(dk.as_bytes());
        Ok(Self {
            key,
            id: MasterKeyId::generate(),
        })
    }

    // ── Accessors ─────────────────────────────────────────────────────────────

    /// Returns the identifier.
    pub fn id(&self) -> MasterKeyId {
        self.id
    }

    /// Exposes raw material for derivation (short-lived reference).
    pub fn raw_bytes(&self) -> &[u8; MASTER_KEY_LEN] {
        &self.key
    }

    /// Public metadata.
    pub fn metadata(&self) -> MasterKeyMetadata {
        MasterKeyMetadata {
            id: self.id,
            created_at: ENTROPY_POOL.random_u64(),
            version: WRAPPING_VERSION,
        }
    }

    // ── Derivation ────────────────────────────────────────────────────────────

    /// Derives a volume key from this master key and a volume identifier.
    pub fn derive_volume_key(&self, volume_id: u64) -> ExofsResult<[u8; 32]> {
        let dk = KeyDerivation::derive_volume_key(&self.key, volume_id)?;
        Ok(*dk.as_bytes())
    }

    /// Derives an index key.
    pub fn derive_index_key(&self, tree_id: u32) -> ExofsResult<[u8; 32]> {
        let dk = KeyDerivation::derive_index_key(&self.key, tree_id)?;
        Ok(*dk.as_bytes())
    }

    /// Derives a generic key with a context.
    pub fn derive_key_for_context(&self, context: &[u8]) -> ExofsResult<[u8; 32]> {
        let dk = KeyDerivation::derive_key(&self.key, b"", context)?;
        Ok(*dk.as_bytes())
    }

    // ── Wrapping / Unwrapping ─────────────────────────────────────────────────

    /// Wraps the master key with a passphrase.
    ///
    /// FIX-F7: KEK = Argon2id(passphrase, salt); **AEAD XChaCha20-Poly1305**
    /// encryption (single audited crypto site) — replaces the former bespoke
    /// XOR+HMAC. AAD = magic || key_id (binds metadata to ciphertext).
    pub fn wrap_with_passphrase(&self, passphrase: &[u8]) -> ExofsResult<WrappedMasterKey> {
        if passphrase.is_empty() {
            return Err(ExofsError::InvalidArgument);
        }
        let salt_raw = ENTROPY_POOL.random_bytes(32)?;
        let mut salt = [0u8; 32];
        salt.copy_from_slice(&salt_raw);
        let nonce_raw = ENTROPY_POOL.random_bytes(24)?;
        let mut nonce = [0u8; 24];
        nonce.copy_from_slice(&nonce_raw);

        let kek = KeyDerivation::derive_from_passphrase_default(passphrase, &salt)?;
        let key = XChaCha20Key(*kek.as_bytes());
        let aad = wrap_aad(MASTER_KEY_MAGIC, self.id);
        let (ct_vec, tag) = XChaCha20Poly1305::encrypt(&key, &Nonce(nonce), &aad, &self.key)?;
        if ct_vec.len() != MASTER_KEY_LEN {
            return Err(ExofsError::InternalError);
        }
        let mut ciphertext = [0u8; MASTER_KEY_LEN];
        ciphertext.copy_from_slice(&ct_vec);

        Ok(WrappedMasterKey {
            magic: MASTER_KEY_MAGIC,
            key_id: self.id,
            salt,
            nonce,
            ciphertext,
            tag: tag.0,
        })
    }

    /// Unwraps a master key from a passphrase.
    ///
    /// AEAD authentication fails (`CorruptedStructure`) if the passphrase is
    /// wrong or if the wrapper has been tampered with.
    pub fn unwrap_from_passphrase(
        wrapped: &WrappedMasterKey,
        passphrase: &[u8],
    ) -> ExofsResult<Self> {
        if wrapped.magic != MASTER_KEY_MAGIC {
            return Err(ExofsError::InvalidMagic);
        }
        let kek = KeyDerivation::derive_from_passphrase_default(passphrase, &wrapped.salt)?;
        let key = XChaCha20Key(*kek.as_bytes());
        let aad = wrap_aad(wrapped.magic, wrapped.key_id);
        let plain = XChaCha20Poly1305::decrypt(
            &key,
            &Nonce(wrapped.nonce),
            &aad,
            &wrapped.ciphertext,
            &Tag(wrapped.tag),
        )
        .map_err(|_| ExofsError::CorruptedStructure)?;
        if plain.len() != MASTER_KEY_LEN {
            return Err(ExofsError::CorruptedStructure);
        }
        let mut key_bytes = [0u8; MASTER_KEY_LEN];
        key_bytes.copy_from_slice(&plain);
        Ok(Self {
            key: key_bytes,
            id: wrapped.key_id,
        })
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Internal helpers
// ─────────────────────────────────────────────────────────────────────────────

/// Wrap AAD: magic (4) || key_id (8). Binds public metadata to the ciphertext
/// (prevents replay/swapping of wrappers).
fn wrap_aad(magic: u32, key_id: MasterKeyId) -> [u8; 12] {
    let mut aad = [0u8; 12];
    aad[..4].copy_from_slice(&magic.to_le_bytes());
    aad[4..12].copy_from_slice(&key_id.0.to_le_bytes());
    aad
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
    fn test_generate_ok() {
        let mk = MasterKey::generate().test_unwrap();
        assert_ne!(*mk.raw_bytes(), [0u8; 32]);
    }

    #[test]
    fn test_generate_different_each_time() {
        let a = MasterKey::generate().test_unwrap();
        let b = MasterKey::generate().test_unwrap();
        assert_ne!(a.raw_bytes(), b.raw_bytes());
    }

    #[test]
    fn test_id_stable() {
        let mk = MasterKey::generate().test_unwrap();
        assert_eq!(mk.id(), mk.id());
    }

    #[test]
    fn test_derive_from_passphrase_ok() {
        let mk = MasterKey::derive_from_passphrase(b"secret", &[1u8; 32]).test_unwrap();
        assert_eq!(mk.raw_bytes().len(), 32);
    }

    #[test]
    fn test_wrap_unwrap_roundtrip() {
        let mk = MasterKey::generate().test_unwrap();
        let orig = *mk.raw_bytes();
        let wrapped = mk.wrap_with_passphrase(b"passphrase").test_unwrap();
        let mk2 = MasterKey::unwrap_from_passphrase(&wrapped, b"passphrase").test_unwrap();
        assert_eq!(*mk2.raw_bytes(), orig);
    }

    #[test]
    fn test_wrap_uses_fresh_salt_and_nonce_per_call() {
        // FIX-F7: each wrap draws a random salt + nonce → two wraps of the
        // SAME key produce different wrappers (no nonce reuse).
        let mk = MasterKey::generate().test_unwrap();
        let w1 = mk.wrap_with_passphrase(b"pw").test_unwrap();
        let w2 = mk.wrap_with_passphrase(b"pw").test_unwrap();
        assert_ne!(w1.salt, w2.salt);
        assert_ne!(w1.nonce, w2.nonce);
        assert_ne!(w1.ciphertext, w2.ciphertext);
    }

    #[test]
    fn test_wrap_wrong_passphrase_fails() {
        let mk = MasterKey::generate().test_unwrap();
        let wrapped = mk.wrap_with_passphrase(b"correct").test_unwrap();
        assert!(MasterKey::unwrap_from_passphrase(&wrapped, b"wrong").is_err());
    }

    #[test]
    fn test_wrap_wrong_magic_fails() {
        let mk = MasterKey::generate().test_unwrap();
        let mut wrapped = mk.wrap_with_passphrase(b"pass").test_unwrap();
        wrapped.magic = 0xDEAD_BEEF;
        assert!(MasterKey::unwrap_from_passphrase(&wrapped, b"pass").is_err());
    }

    #[test]
    fn test_wrap_tampered_ct_fails() {
        let mk = MasterKey::generate().test_unwrap();
        let mut wrapped = mk.wrap_with_passphrase(b"pass").test_unwrap();
        wrapped.ciphertext[0] ^= 0xFF;
        assert!(MasterKey::unwrap_from_passphrase(&wrapped, b"pass").is_err());
    }

    #[test]
    fn test_derive_volume_key_ok() {
        let mk = MasterKey::generate().test_unwrap();
        let vk = mk.derive_volume_key(1).test_unwrap();
        assert_eq!(vk.len(), 32);
    }

    #[test]
    fn test_derive_volume_different_ids() {
        let mk = MasterKey::generate().test_unwrap();
        let vk1 = mk.derive_volume_key(1).test_unwrap();
        let vk2 = mk.derive_volume_key(2).test_unwrap();
        assert_ne!(vk1, vk2);
    }

    #[test]
    fn test_derive_index_key_ok() {
        let mk = MasterKey::generate().test_unwrap();
        let ik = mk.derive_index_key(42).test_unwrap();
        assert_eq!(ik.len(), 32);
    }

    #[test]
    fn test_master_key_id_display() {
        let id = MasterKeyId(0x1234);
        assert!(format!("{id}").contains("MasterKey"));
    }

    #[test]
    fn test_from_bytes_roundtrip() {
        let kb = [0xABu8; 32];
        let id = MasterKeyId::generate();
        let mk = MasterKey::from_bytes(kb, id);
        assert_eq!(*mk.raw_bytes(), kb);
    }
}
