//! The errors of ExoFS, as the errno that a program sees.

use crate::fs::exofs::core::ExofsError;

// ─────────────────────────────────────────────────────────────────────────────
// POSIX errno codes
// ─────────────────────────────────────────────────────────────────────────────

pub const ENOENT: i64 = -2;
pub const EIO: i64 = -5;
pub const ENOMEM: i64 = -12;
pub const EACCES: i64 = -13;
pub const EBUSY: i64 = -16;
pub const EEXIST: i64 = -17;
pub const ENODIR: i64 = -20;
pub const EINVAL: i64 = -22;
pub const ENOSPC: i64 = -28;
pub const ERANGE: i64 = -34;
pub const EPROTO: i64 = -71;
pub const EBADMSG: i64 = -74;
pub const EOVERFLOW: i64 = -75;
pub const ENOTSUP: i64 = -95;
pub const ENOEPOCH: i64 = -130;
pub const EGCFULL: i64 = -131;
pub const EQUOTA: i64 = -132;
pub const EEPOCHFULL: i64 = -133;
pub const ECOMMIT: i64 = -134;

// ─────────────────────────────────────────────────────────────────────────────
// ExofsError -> POSIX errno
// ─────────────────────────────────────────────────────────────────────────────

#[inline]
pub fn exofs_err_to_errno(e: ExofsError) -> i64 {
    match e {
        ExofsError::NoMemory => ENOMEM,
        ExofsError::NoSpace => ENOSPC,
        ExofsError::IoError => EIO,
        ExofsError::PartialWrite => EIO,
        ExofsError::OffsetOverflow => EOVERFLOW,
        ExofsError::InvalidMagic => EBADMSG,
        ExofsError::ChecksumMismatch => EBADMSG,
        ExofsError::IncompatibleVersion => EPROTO,
        ExofsError::CorruptedStructure => EBADMSG,
        ExofsError::CorruptedChain => EBADMSG,
        ExofsError::ObjectNotFound => ENOENT,
        ExofsError::BlobNotFound => ENOENT,
        ExofsError::ObjectAlreadyExists => EEXIST,
        ExofsError::WrongObjectKind => EINVAL,
        ExofsError::WrongObjectClass => EINVAL,
        ExofsError::InvalidPathComponent => EINVAL,
        ExofsError::PathTooLong => ERANGE,
        ExofsError::TooManySymlinks => ERANGE,
        ExofsError::DirectoryNotEmpty => EBUSY,
        ExofsError::NotADirectory => ENODIR,
        ExofsError::PermissionDenied => EACCES,
        ExofsError::QuotaExceeded => EQUOTA,
        ExofsError::SecretBlobIdLeakPrevented => EACCES,
        ExofsError::NoValidEpoch => ENOEPOCH,
        ExofsError::EpochFull => EEPOCHFULL,
        ExofsError::CommitInProgress => ECOMMIT,
        ExofsError::GcQueueFull => EGCFULL,
        ExofsError::RefCountUnderflow => EIO,
        ExofsError::NotSupported => ENOTSUP,
        ExofsError::InvalidArgument => EINVAL,
        ExofsError::InternalError => EIO,
        _ => EIO,
    }
}

/// Serializes a POD struct into a byte array.
#[inline]
pub fn kernel_struct_to_bytes<T: Copy, const N: usize>(val: &T) -> [u8; N] {
    let mut out = [0u8; N];
    if core::mem::size_of::<T>() != N {
        return out;
    }
    // SAFETY: `out` has the exact size of `T`; byte-by-byte read without
    // creating an aliased typed reference.
    unsafe {
        core::ptr::copy_nonoverlapping(val as *const T as *const u8, out.as_mut_ptr(), N);
    }
    out
}
