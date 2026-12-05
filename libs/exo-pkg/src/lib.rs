//! # exo-pkg — Exo-OS native package format and integrity verification
//!
//! Specification: docs/Vision v0.2.0/SPEC-EXO-PKG-STRATA.md
//!
//! Exo-OS packages are built on a signed archive containing a mandatory
//! declarative manifest (`PackageManifest`) and a set of ExoFS blobs (`ExoAR`).
//!
//! Enforced invariants:
//! - Fail-closed security: reject any package without a valid signature or with a corrupted manifest.
//! - RULE SRV-04: delegate Ed25519 signature verification to `crypto_server`.
//! - SRV-02: strict #![no_std], zero uncontrolled allocations.

#![no_std]

pub mod manifest;
pub mod verify;

pub use manifest::{
    PackageManifest,
    PKG_CAP_CRYPTO, PKG_CAP_DISPLAY, PKG_CAP_IPC, PKG_CAP_NETWORK, PKG_CAP_RAW_IO, PKG_CAP_STORAGE,
    PLEDGE_CPATH, PLEDGE_EXEC, PLEDGE_INET, PLEDGE_RPATH, PLEDGE_STDIO, PLEDGE_UNIX, PLEDGE_WPATH,
};
pub use verify::verify_package_signature;

/// Exo-OS package header magic ("EXOPKG_0" in little-endian)
pub const EXOPKG_MAGIC: u64 = 0x305F_474B_504F_5845;
pub const EXOPKG_VERSION: u16 = 1;

/// Exo-OS package management errors
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PkgError {
    InvalidPackageMagic,
    UnsupportedVersion(u16),
    ManifestTooShort,
    InvalidManifestMagic,
    MalformedManifest,
    SignatureVerificationFailed,
    CryptoServerError(i64),
    CorruptArchive,
}

/// Binary header of an Exo-OS native package (128 bytes)
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct PackageHeader {
    pub magic: u64,
    pub version: u16,
    pub flags: u16,
    pub manifest_offset: u32,
    pub manifest_len: u32,
    pub payload_offset: u64,
    pub payload_len: u64,
    pub signature: [u8; 64],
    pub signer_pubkey: [u8; 32],
}

impl PackageHeader {
    pub const fn empty() -> Self {
        Self {
            magic: EXOPKG_MAGIC,
            version: EXOPKG_VERSION,
            flags: 0,
            manifest_offset: 0,
            manifest_len: 0,
            payload_offset: 0,
            payload_len: 0,
            signature: [0u8; 64],
            signer_pubkey: [0u8; 32],
        }
    }

    /// Validates the package header
    pub fn validate(&self) -> Result<(), PkgError> {
        if self.magic != EXOPKG_MAGIC {
            return Err(PkgError::InvalidPackageMagic);
        }
        if self.version != EXOPKG_VERSION {
            return Err(PkgError::UnsupportedVersion(self.version));
        }
        Ok(())
    }
}
