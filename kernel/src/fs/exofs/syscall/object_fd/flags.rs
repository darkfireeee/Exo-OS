//! # fs/exofs/syscall/object_fd/flags.rs — Object descriptor open flags
//!
//! Defines POSIX-compatible constants for `open` (O_RDONLY, O_WRONLY, O_RDWR, etc.)
//! along with parsing and validation methods.

pub const O_RDONLY: u32 = 0x0000;
pub const O_WRONLY: u32 = 0x0001;
pub const O_RDWR: u32 = 0x0002;
pub const O_CREAT: u32 = 0x0040;
pub const O_EXCL: u32 = 0x0080;
pub const O_TRUNC: u32 = 0x0200;
pub const O_APPEND: u32 = 0x0400;
pub const O_NONBLOCK: u32 = 0x0800;
pub const O_NOFOLLOW: u32 = 0x0002_0000;

/// Mask of valid flags recognized by ExoFS (aligned with Linux / POSIX).
pub const VALID_FLAGS: u32 = 0x007F_FFFF;

/// Returns true if the flags allow reading.
#[inline]
pub fn can_read(flags: u32) -> bool {
    let rw = flags & 0x0003;
    rw == O_RDONLY || rw == O_RDWR
}

/// Returns true if the flags allow writing.
#[inline]
pub fn can_write(flags: u32) -> bool {
    let rw = flags & 0x0003;
    rw == O_WRONLY || rw == O_RDWR
}

/// Validates open flags (only known bits are accepted).
#[inline]
pub fn validate(flags: u32) -> bool {
    // Neither to read nor to write: a file that nobody has checked.
    const NO_ACCESS: u32 = 3;
    flags & !VALID_FLAGS == 0 && flags & 3 != NO_ACCESS
}
