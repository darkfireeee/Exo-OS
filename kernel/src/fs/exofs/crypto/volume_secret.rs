//! volume_secret.rs — ExoFS volume secret: PERSISTENT root for blob encryption
//! (FIX-F2).
//!
//! ## Fixed problem
//! `BlobId` is a **public** content hash (Blake3). Deriving the encryption key
//! solely from `BlobId` provides **no** confidentiality: anyone knowing the content
//! (or the path -> `BlobId` via PathIndex) can recompute the key.
//!
//! ## Fix
//! Incorporate a **secret volume key**, installed on mount (`set_volume_key`),
//! unwrapped from the superblock via a KEK (Argon2id passphrase / TPM or Secure Boot
//! sealed key). Each blob's encryption key becomes
//! `HKDF-BLAKE3(ikm = volume_key, info = blob_id)`.
//!
//! ## Anti-"false security" stance
//! While **no** volume key is installed, `volume_key()` returns `None` and the
//! encryption pipeline **refuses** to operate (explicit error) rather than deriving
//! an attacker-computable key. Under `cfg(test)`, a deterministic key is provided
//! to allow encryption round-trips.
//!
//! > Mount-time key installation (KEK source) is an architecture decision
//! > documented in `docs/SECURITE/AUDIT-100-PERCENT.md` (F1/F2).

use spin::Once;

/// Active volume key (installed on mount in encrypted mode).
static VOLUME_KEY: Once<[u8; 32]> = Once::new();

/// Installs the unwrapped volume key. Idempotent: first call wins
/// (superblock is mounted only once).
pub fn set_volume_key(key: [u8; 32]) {
    VOLUME_KEY.call_once(|| key);
}

/// Returns the volume key if installed, otherwise `None`.
///
/// `None` means: volume not mounted in encrypted mode -> encryption-at-rest
/// is honestly **inactive** (no false security).
#[inline]
pub fn volume_key() -> Option<[u8; 32]> {
    #[cfg(test)]
    {
        // In tests: deterministic key for encrypt/decrypt round-trips.
        return Some(VOLUME_KEY.get().copied().unwrap_or([0x7Au8; 32]));
    }
    #[cfg(not(test))]
    {
        VOLUME_KEY.get().copied()
    }
}

/// True if a REAL volume key has been installed (excluding test default).
#[inline]
pub fn is_installed() -> bool {
    VOLUME_KEY.get().is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn volume_key_present_in_tests() {
        // Test default guarantees a deterministic key.
        assert!(volume_key().is_some());
        assert_eq!(volume_key().unwrap(), [0x7Au8; 32]);
    }
}
