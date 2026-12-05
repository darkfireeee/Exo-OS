// SPDX-License-Identifier: GPL-3.0
// ExoFS — object_kind/secret.rs
// SecretDescriptor — access-controlled encrypted objects.
//
// Rules:
//   SEC-03 : BlobId of a Secret = Blake3(plaintext) BEFORE encryption
//   SEC-04 : content never logged, never in stats
//   ONDISK-01 : SecretDescriptorDisk #[repr(C, packed)]
//   ARITH-02  : checked_add / saturating_* everywhere

use core::fmt;
use core::mem;

use crate::fs::exofs::core::flags::ObjectFlags;
use crate::fs::exofs::core::{
    blake3_hash, compute_blob_id, BlobId, DiskOffset, EpochId, ExofsError, ExofsResult, ObjectId,
};

// ── Constants ───────────────────────────────────────────────────────────────────

/// Magic of a SecretDescriptorDisk.
pub const SECRET_DESCRIPTOR_MAGIC: u32 = 0x5EC4_E700;

/// Format version of SecretDescriptorDisk.
pub const SECRET_DESCRIPTOR_VERSION: u8 = 1;

/// Maximum size of a Secret object (16 MiB) — enough for keys and certificates.
pub const SECRET_MAX_SIZE: u64 = 16 * 1024 * 1024;

/// Nonce length for AES-256-GCM.
pub const SECRET_NONCE_LEN: usize = 12;

/// Length of a GCM authentication tag.
pub const SECRET_AUTH_TAG_LEN: usize = 16;

/// Length of a derived key (KEK hash).
pub const SECRET_KEY_ID_LEN: usize = 32;

// ── Encryption algorithms ──────────────────────────────────────────────────────

/// Supported encryption algorithm.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum SecretCipher {
    /// AES-256-GCM (AEAD).
    Aes256Gcm = 0x01,
    /// ChaCha20-Poly1305 (AEAD).
    ChaCha20Poly1305 = 0x02,
    Unknown = 0xFF,
}

impl SecretCipher {
    pub fn from_u8(v: u8) -> Self {
        match v {
            0x01 => Self::Aes256Gcm,
            0x02 => Self::ChaCha20Poly1305,
            _ => Self::Unknown,
        }
    }
}

impl fmt::Display for SecretCipher {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Aes256Gcm => write!(f, "AES-256-GCM"),
            Self::ChaCha20Poly1305 => write!(f, "ChaCha20-Poly1305"),
            Self::Unknown => write!(f, "unknown"),
        }
    }
}

// ── SecretDescriptorDisk ───────────────────────────────────────────────────────

/// On-disk representation of a Secret descriptor (192 bytes, ONDISK-01).
///
/// Layout:
/// ```text
///   0..  3  magic           u32
///   4.. 35  plaintext_bid   [u8;32]  — Blake3(plaintext) = BlobId SEC-03
///  36.. 67  object_id       [u8;32]
///  68.. 75  disk_offset     u64      — offset of encrypted payload
///  76.. 83  ciphertext_size u64      — size of encrypted payload
///  84.. 91  plaintext_size  u64      — original size (BEFORE encryption)
///  92..103  nonce           [u8;12]  — AEAD nonce
/// 104..119  auth_tag        [u8;16]  — AEAD tag
/// 120..151  key_id          [u8;32]  — hash of the KEK used
/// 152..159  epoch_create    u64
/// 160..161  flags           u16
/// 162       cipher          u8
/// 163       version         u8
/// 164..175  _pad            [u8;12]
/// 176..191  checksum        [u8;16]  — truncated Blake3(first 176 bytes)
/// ```
#[repr(C, packed)]
#[derive(Copy, Clone)]
pub struct SecretDescriptorDisk {
    pub magic: u32,
    pub plaintext_bid: [u8; 32], // BlobId of plaintext (SEC-03)
    pub object_id: [u8; 32],
    pub disk_offset: u64,
    pub ciphertext_size: u64,
    pub plaintext_size: u64,
    pub nonce: [u8; SECRET_NONCE_LEN],
    pub auth_tag: [u8; SECRET_AUTH_TAG_LEN],
    pub key_id: [u8; SECRET_KEY_ID_LEN],
    pub epoch_create: u64,
    pub flags: u16,
    pub cipher: u8,
    pub version: u8,
    pub _pad: [u8; 12],
    pub checksum: [u8; 16],
}

const _: () = assert!(
    mem::size_of::<SecretDescriptorDisk>() == 192,
    "SecretDescriptorDisk doit être 192 octets (ONDISK-01)"
);

impl SecretDescriptorDisk {
    pub fn compute_checksum(&self) -> [u8; 16] {
        let raw: &[u8; 192] =
            // SAFETY: pointer derived from a slice whose length was verified.
            unsafe { &*(self as *const SecretDescriptorDisk as *const [u8; 192]) };
        let full = blake3_hash(&raw[..176]);
        let mut out = [0u8; 16];
        out.copy_from_slice(&full[..16]);
        out
    }

    pub fn verify(&self) -> ExofsResult<()> {
        if self.magic != SECRET_DESCRIPTOR_MAGIC {
            return Err(ExofsError::Corrupt);
        }
        if self.version != SECRET_DESCRIPTOR_VERSION {
            return Err(ExofsError::IncompatibleVersion);
        }
        if matches!(SecretCipher::from_u8(self.cipher), SecretCipher::Unknown) {
            return Err(ExofsError::InvalidArgument);
        }
        let computed = self.compute_checksum();
        if self.checksum != computed {
            return Err(ExofsError::Corrupt);
        }
        Ok(())
    }
}

impl fmt::Debug for SecretDescriptorDisk {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // SEC-04: never log content, nonce, or auth_tag.
        write!(
            f,
            "SecretDescriptorDisk {{ cipher: {}, flags: {:#x} }}",
            { self.cipher },
            { self.flags },
        )
    }
}

// ── SecretAccessRecord ──────────────────────────────────────────────────────────

/// Record of an access to a Secret (minimal audit trail, SEC-04).
///
/// NEVER stores the content or key — only IDs and epochs.
#[derive(Copy, Clone, Debug)]
pub struct SecretAccessRecord {
    /// ID of the accessed Secret object.
    pub object_id: ObjectId,
    /// Access epoch.
    pub epoch_access: EpochId,
    /// Hash of the requester's identity (capability hash).
    pub accessor_hash: [u8; 32],
    /// True if the read succeeded.
    pub success: bool,
}

impl SecretAccessRecord {
    pub fn new(
        object_id: ObjectId,
        epoch: EpochId,
        accessor_hash: [u8; 32],
        success: bool,
    ) -> Self {
        Self {
            object_id,
            epoch_access: epoch,
            accessor_hash,
            success,
        }
    }
}

impl fmt::Display for SecretAccessRecord {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // SEC-04: do not log accessor_hash in plaintext.
        write!(
            f,
            "SecretAccess {{ object: {:02x?}, epoch: {}, ok: {} }}",
            &self.object_id.0[..4],
            self.epoch_access.0,
            self.success,
        )
    }
}

// ── In-memory SecretDescriptor ─────────────────────────────────────────────────

/// In-memory descriptor of an ExoFS Secret object.
///
/// Encrypted content stays on disk; only metadata is kept here.
/// SEC-04: no field holds the plaintext or the encryption key.
pub struct SecretDescriptor {
    /// BlobId of the plaintext (BEFORE encryption), SEC-03.
    pub plaintext_bid: BlobId,
    /// Owning object.
    pub object_id: ObjectId,
    /// Disk offset of the encrypted payload.
    pub disk_offset: DiskOffset,
    /// Size of the ciphertext (stored on disk).
    pub ciphertext_size: u64,
    /// Size of the original plaintext.
    pub plaintext_size: u64,
    /// AEAD nonce (12 bytes for AES-256-GCM).
    pub nonce: [u8; SECRET_NONCE_LEN],
    /// AEAD authentication tag.
    pub auth_tag: [u8; SECRET_AUTH_TAG_LEN],
    /// ID of the KEK (Key Encryption Key) used.
    pub key_id: [u8; SECRET_KEY_ID_LEN],
    /// Creation epoch.
    pub epoch_create: EpochId,
    /// Object flags (must include ENCRYPTED).
    pub flags: u16,
    /// Encryption algorithm.
    pub cipher: SecretCipher,
}

impl SecretDescriptor {
    // ── Constructors ───────────────────────────────────────────────────────────

    /// Creates a Secret descriptor.
    ///
    /// `plaintext_bid` must be computed by the caller on the plaintext
    /// BEFORE encryption (SEC-03).
    ///
    /// The ciphertext is already encrypted and placed on disk by the caller.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        plaintext_bid: BlobId,
        object_id: ObjectId,
        disk_offset: DiskOffset,
        ciphertext_size: u64,
        plaintext_size: u64,
        nonce: [u8; SECRET_NONCE_LEN],
        auth_tag: [u8; SECRET_AUTH_TAG_LEN],
        key_id: [u8; SECRET_KEY_ID_LEN],
        epoch_create: EpochId,
        cipher: SecretCipher,
    ) -> ExofsResult<Self> {
        if plaintext_size > SECRET_MAX_SIZE {
            return Err(ExofsError::Overflow);
        }
        if matches!(cipher, SecretCipher::Unknown) {
            return Err(ExofsError::InvalidArgument);
        }
        Ok(Self {
            plaintext_bid,
            object_id,
            disk_offset,
            ciphertext_size,
            plaintext_size,
            nonce,
            auth_tag,
            key_id,
            epoch_create,
            flags: ObjectFlags::ENCRYPTED.0,
            cipher,
        })
    }

    /// Reconstructs from on-disk (HDR-03: verify() first).
    pub fn from_disk(d: &SecretDescriptorDisk) -> ExofsResult<Self> {
        d.verify()?;
        let cipher = SecretCipher::from_u8(d.cipher);
        Ok(Self {
            plaintext_bid: BlobId(d.plaintext_bid),
            object_id: ObjectId(d.object_id),
            disk_offset: DiskOffset(d.disk_offset),
            ciphertext_size: d.ciphertext_size,
            plaintext_size: d.plaintext_size,
            nonce: d.nonce,
            auth_tag: d.auth_tag,
            key_id: d.key_id,
            epoch_create: EpochId(d.epoch_create),
            flags: d.flags,
            cipher,
        })
    }

    // ── Serialization ──────────────────────────────────────────────────────────

    pub fn to_disk(&self) -> SecretDescriptorDisk {
        let mut d = SecretDescriptorDisk {
            magic: SECRET_DESCRIPTOR_MAGIC,
            plaintext_bid: self.plaintext_bid.0,
            object_id: self.object_id.0,
            disk_offset: self.disk_offset.0,
            ciphertext_size: self.ciphertext_size,
            plaintext_size: self.plaintext_size,
            nonce: self.nonce,
            auth_tag: self.auth_tag,
            key_id: self.key_id,
            epoch_create: self.epoch_create.0,
            flags: self.flags,
            cipher: self.cipher as u8,
            version: SECRET_DESCRIPTOR_VERSION,
            _pad: [0; 12],
            checksum: [0; 16],
        };
        d.checksum = d.compute_checksum();
        d
    }

    // ── SEC-03: BlobId verification on plaintext ──────────────────────────────

    /// Verifies that `plaintext` matches the recorded BlobId (SEC-03).
    ///
    /// SEC-04: plaintext is never logged.
    pub fn verify_plaintext_id(&self, plaintext: &[u8]) -> ExofsResult<()> {
        let computed = compute_blob_id(plaintext);
        if computed != self.plaintext_bid {
            return Err(ExofsError::Corrupt);
        }
        Ok(())
    }

    /// True if the object has the ENCRYPTED flag (must always be true).
    #[inline]
    pub fn is_encrypted(&self) -> bool {
        self.flags & ObjectFlags::ENCRYPTED.0 != 0
    }

    // ── Validation ────────────────────────────────────────────────────────────

    pub fn validate(&self) -> ExofsResult<()> {
        if !self.is_encrypted() {
            // A Secret without the ENCRYPTED flag is inconsistent.
            return Err(ExofsError::Corrupt);
        }
        if self.plaintext_size > SECRET_MAX_SIZE {
            return Err(ExofsError::Overflow);
        }
        if matches!(self.cipher, SecretCipher::Unknown) {
            return Err(ExofsError::InvalidArgument);
        }
        Ok(())
    }
}

// SEC-04: Display never shows content, nonce, or key.
impl fmt::Display for SecretDescriptor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "SecretDescriptor {{ cipher: {}, size: {} B, encrypted: {} }}",
            self.cipher,
            self.plaintext_size,
            self.is_encrypted(),
        )
    }
}

impl fmt::Debug for SecretDescriptor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

// ── Public utility functions ───────────────────────────────────────────────────

/// Verifies that an object's flags are consistent with a Secret object.
///
/// MUST include ENCRYPTED.
pub fn secret_flags_valid(flags: ObjectFlags) -> bool {
    flags.contains(ObjectFlags::ENCRYPTED)
}

/// Computes the BlobId of the plaintext (SEC-03: BEFORE encryption).
///
/// SEC-04: data NEVER logged.
pub fn secret_compute_plaintext_id(plaintext: &[u8]) -> BlobId {
    compute_blob_id(plaintext)
}

// ── SecretStats ──────────────────────────────────────────────────────────────────

/// Aggregated statistics for Secret objects.
///
/// SEC-04: no content statistics.
#[derive(Default, Debug)]
pub struct SecretStats {
    pub total: u64,
    pub aes256gcm_count: u64,
    pub chacha20poly_count: u64,
    pub total_cipher_bytes: u64, // aggregate ciphertext size
    pub access_deny_count: u64,
    pub access_grant_count: u64,
}

impl SecretStats {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn record(&mut self, s: &SecretDescriptor) {
        self.total = self.total.saturating_add(1);
        self.total_cipher_bytes = self.total_cipher_bytes.saturating_add(s.ciphertext_size);
        match s.cipher {
            SecretCipher::Aes256Gcm => {
                self.aes256gcm_count = self.aes256gcm_count.saturating_add(1)
            }
            SecretCipher::ChaCha20Poly1305 => {
                self.chacha20poly_count = self.chacha20poly_count.saturating_add(1)
            }
            _ => {}
        }
    }

    pub fn record_access(&mut self, rec: &SecretAccessRecord) {
        if rec.success {
            self.access_grant_count = self.access_grant_count.saturating_add(1);
        } else {
            self.access_deny_count = self.access_deny_count.saturating_add(1);
        }
    }
}

impl fmt::Display for SecretStats {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "SecretStats {{ total: {}, aes: {}, cha: {}, \
             grants: {}, denies: {} }}",
            self.total,
            self.aes256gcm_count,
            self.chacha20poly_count,
            self.access_grant_count,
            self.access_deny_count,
        )
    }
}

// ── Tests ──────────────────────────────────────────────────────────────────────

#[cfg(test)]
use crate::fs::exofs::test_support::TestUnwrapExt;
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_secret_descriptor_disk_size() {
        assert_eq!(mem::size_of::<SecretDescriptorDisk>(), 192);
    }

    #[test]
    fn test_secret_flags_valid() {
        let good = ObjectFlags(ObjectFlags::ENCRYPTED.0);
        let bad = ObjectFlags(0);
        assert!(secret_flags_valid(good));
        assert!(!secret_flags_valid(bad));
    }

    #[test]
    fn test_plaintext_id_mismatch() {
        let data = b"my secret";
        let bid = secret_compute_plaintext_id(data);
        let s = SecretDescriptor::new(
            bid,
            ObjectId([0; 32]),
            DiskOffset(0),
            100,
            data.len() as u64,
            [0u8; 12],
            [0u8; 16],
            [0u8; 32],
            EpochId(1),
            SecretCipher::Aes256Gcm,
        )
        .test_unwrap();
        assert!(s.verify_plaintext_id(data).is_ok());
        assert!(s.verify_plaintext_id(b"tampered").is_err());
    }

    #[test]
    fn test_to_disk_roundtrip() {
        let data = b"secret payload";
        let bid = secret_compute_plaintext_id(data);
        let orig = SecretDescriptor::new(
            bid,
            ObjectId([1; 32]),
            DiskOffset(8192),
            200,
            data.len() as u64,
            [0u8; 12],
            [0xFF; 16],
            [0xAB; 32],
            EpochId(5),
            SecretCipher::ChaCha20Poly1305,
        )
        .test_unwrap();
        let disk = orig.to_disk();
        disk.verify().test_expect("verify doit réussir");
        let back = SecretDescriptor::from_disk(&disk).test_unwrap();
        assert_eq!(back.plaintext_size, data.len() as u64);
        assert!(matches!(back.cipher, SecretCipher::ChaCha20Poly1305));
    }
}
