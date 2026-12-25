//! Security version: a number at the end of a signed body, before the signature.
//!
//! It only goes up when a published version must never start again, because of a flaw. The
//! boot loader remembers the highest one it has seen, and refuses anything older.

use crate::{verify_image, KernelVerdict, SIG_FOOTER_SIZE};

pub const VERSION_MARKER: [u8; 8] = *b"EXOVER01";
/// Marker, then the version.
pub const VERSION_SIZE: usize = 16;

/// Splits a body from its version: 0 if it has none.
pub fn split_version(body: &[u8]) -> (&[u8], u64) {
    let Some((rest, trailer)) = body.len().checked_sub(VERSION_SIZE).map(|at| body.split_at(at)) else {
        return (body, 0);
    };
    let (marker, version) = trailer.split_at(8);
    match version.try_into() {
        Ok(version) if marker == VERSION_MARKER => (rest, u64::from_le_bytes(version)),
        _ => (body, 0),
    }
}

/// The body of a signed file and its security version, once the signature is checked.
pub fn open_signed<'a>(file: &'a [u8], key: &[u8; 32]) -> Result<(&'a [u8], u64), KernelVerdict> {
    match verify_image(file, key) {
        KernelVerdict::Verified => Ok(split_version(&file[..file.len() - SIG_FOOTER_SIZE])),
        refused => Err(refused),
    }
}

/// Puts a version at the end of a body, in place of the one it may have.
#[cfg(feature = "std")]
pub fn with_version(body: &[u8], version: u64) -> std::vec::Vec<u8> {
    let mut out = split_version(body).0.to_vec();
    out.extend_from_slice(&VERSION_MARKER);
    out.extend_from_slice(&version.to_le_bytes());
    out
}
