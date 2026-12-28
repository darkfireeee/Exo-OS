//! The errors of the bridge, and their numbers for programs.

use alloc::vec::Vec;
use core::mem::size_of;
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use spin::Mutex;

use crate::security::capability::files;
use crate::fs::exofs::cache::BLOB_CACHE;
use crate::fs::exofs::core::{BlobId, ExofsError, ObjectId};
use crate::fs::exofs::syscall::object_fd::OBJECT_TABLE;
use crate::arch::x86_64::smp::kernel_lock::shares_now;
use crate::ipc::core::types::IpcError;
use crate::syscall::validation::{copy_from_user, read_user_typed};
use super::steps::TTY_ENDPOINT_CACHE;

/// The answer of a call that shares the kernel, and cannot go on so: see `syscall/together/names.rs`. No program gets it.
pub const START_AGAIN_ALONE: i64 = i64::MIN;

/// To be asked before what several processors cannot do at the same time: reading the disk, waiting for a server.
#[inline]
pub fn only_alone() -> Result<(), FsBridgeError> {
    if shares_now() { Err(FsBridgeError::Alone) } else { Ok(()) }
}

/// Errors returned by the fs bridge.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FsBridgeError {
    /// No such process (ESRCH).
    NoSuchProcess,
    /// fs/ not yet initialized (FS_READY = false).
    NotReady,
    /// Invalid file descriptor.
    BadFd,
    /// Invalid or too long path.
    BadPath,
    /// File not found.
    NotFound,
    /// Permission denied.
    PermDenied,
    /// Invalid userspace pointer (EFAULT).
    Fault,
    /// Invalid argument.
    Invalid,
    /// Insufficient disk space.
    NoSpace,
    /// Insufficient kernel memory.
    NoMemory,
    /// Already exists.
    Exists,
    /// Not a directory.
    NotDir,
    /// Is a directory (not a regular file).
    IsDir,
    /// Directory not empty.
    NotEmpty,
    /// Symlink loop.
    Loop,
    /// Unspecified I/O error.
    Io,
    /// Non-blocking operation with no data available.
    WouldBlock,
    /// Blocking call interrupted by a signal.
    Interrupted,
    /// Write to pipe with no reader.
    BrokenPipe,
    /// Socket is not connected (ENOTCONN).
    NotConnected,
    /// Illegal seek (pipe, socket, etc.) (ESPIPE).
    IllegalSeek,
    /// Buffer too small for result (ERANGE).
    Range,
    /// Inappropriate ioctl for device (ENOTTY).
    NotTty,
    /// Protocol/socket option not available (ENOPROTOOPT).
    NoProtoOpt,
    /// Connection refused (ECONNREFUSED).
    ConnRefused,
    /// Address already in use (EADDRINUSE).
    AddrInUse,
    /// Message too long (EMSGSIZE).
    MsgSize,
    /// Operation not supported (EOPNOTSUPP).
    OpNotSupp,
    /// Transport endpoint is already connected (EISCONN).
    IsConn,
    /// Operation not permitted (EPERM).
    OpNotPermitted,
    /// Too many open/inflight file descriptors (EMFILE).
    TooManyFds,
    /// Too many references (ETOOMANYREFS).
    TooManyRefs,
    /// Program that may be running (ETXTBSY).
    TextBusy,
    /// Something that is kept as it was (EROFS).
    ReadOnly,
    /// Nothing has changed, and the call has to start again alone in the kernel.
    Alone,
    /// Any other error of a service, such as the network: the program gets the same.
    Errno(i16),
}

impl FsBridgeError {
    /// Converts to POSIX errno (negative value).
    pub fn to_errno(self) -> i64 {
        match self {
            FsBridgeError::Errno(errno) => errno as i64,
            FsBridgeError::NoSuchProcess => -3, // ESRCH
            FsBridgeError::NotReady => -11,   // EAGAIN
            FsBridgeError::BadFd => -9,       // EBADF
            FsBridgeError::BadPath => -22,    // EINVAL
            FsBridgeError::NotFound => -2,    // ENOENT
            FsBridgeError::PermDenied => -13, // EACCES
            FsBridgeError::Fault => -14,      // EFAULT
            FsBridgeError::Invalid => -22,    // EINVAL
            FsBridgeError::NoSpace => -28,    // ENOSPC
            FsBridgeError::NoMemory => -12,   // ENOMEM
            FsBridgeError::Exists => -17,     // EEXIST
            FsBridgeError::NotDir => -20,     // ENOTDIR
            FsBridgeError::IsDir => -21,      // EISDIR
            FsBridgeError::NotEmpty => -39,   // ENOTEMPTY
            FsBridgeError::Loop => -40,       // ELOOP
            FsBridgeError::Io => -5,          // EIO
            FsBridgeError::WouldBlock => -11, // EAGAIN
            FsBridgeError::Interrupted => -4, // EINTR
            FsBridgeError::BrokenPipe => -32, // EPIPE
            FsBridgeError::NotConnected => -107, // ENOTCONN
            FsBridgeError::IllegalSeek => -29, // ESPIPE
            FsBridgeError::Range => -34,      // ERANGE
            FsBridgeError::NotTty => -25,     // ENOTTY
            FsBridgeError::NoProtoOpt => -92, // ENOPROTOOPT
            FsBridgeError::ConnRefused => -111, // ECONNREFUSED
            FsBridgeError::AddrInUse => -98,  // EADDRINUSE
            FsBridgeError::MsgSize => -90,    // EMSGSIZE
            FsBridgeError::OpNotSupp => -95,  // EOPNOTSUPP
            FsBridgeError::IsConn => -106,    // EISCONN
            FsBridgeError::OpNotPermitted => -1, // EPERM
            FsBridgeError::TooManyFds => -24, // EMFILE
            FsBridgeError::TooManyRefs => -109, // ETOOMANYREFS
            FsBridgeError::TextBusy => -26,   // ETXTBSY
            FsBridgeError::ReadOnly => -30,   // EROFS
            // Alone, there is nothing to start again.
            FsBridgeError::Alone if !shares_now() => -5, // EIO
            FsBridgeError::Alone => START_AGAIN_ALONE,
        }
    }
}

pub fn ipc_to_fs_error(err: IpcError) -> FsBridgeError {
    match err {
        IpcError::WouldBlock | IpcError::QueueEmpty | IpcError::QueueFull => {
            FsBridgeError::WouldBlock
        }
        IpcError::Timeout => FsBridgeError::WouldBlock,
        IpcError::OutOfResources | IpcError::ResourceExhausted => {
            FsBridgeError::NoMemory
        }
        IpcError::NotFound
        | IpcError::EndpointNotFound
        | IpcError::Closed => {
            TTY_ENDPOINT_CACHE.store(0, Ordering::Release);
            FsBridgeError::NotReady
        }
        IpcError::PermissionDenied => FsBridgeError::PermDenied,
        IpcError::MessageTooLarge => FsBridgeError::Invalid,
        _ => FsBridgeError::Invalid,
    }
}

pub fn errno_to_fs_error(errno: i64) -> FsBridgeError {
    match errno {
        -1 => FsBridgeError::OpNotPermitted,
        -2 => FsBridgeError::NotFound,
        -4 => FsBridgeError::Interrupted,
        -9 => FsBridgeError::BadFd,
        -11 => FsBridgeError::WouldBlock,
        -12 => FsBridgeError::NoMemory,
        -13 => FsBridgeError::PermDenied,
        -14 => FsBridgeError::Fault,
        -22 => FsBridgeError::Invalid,
        -25 => FsBridgeError::NotTty,
        -32 => FsBridgeError::BrokenPipe,
        -4095..=-1 => FsBridgeError::Errno(errno as i16),
        _ => FsBridgeError::Io,
    }
}

#[inline]
pub fn exofs_to_bridge_error(err: ExofsError) -> FsBridgeError {
    match err {
        ExofsError::ObjectNotFound | ExofsError::BlobNotFound => {
            FsBridgeError::NotFound
        }
        ExofsError::PermissionDenied => FsBridgeError::PermDenied,
        // Whoever is alone has them read.
        ExofsError::PagesAbsent => FsBridgeError::Alone,
        ExofsError::InvalidArgument
        | ExofsError::InvalidPathComponent
        | ExofsError::InvalidState
        | ExofsError::InvalidSize
        | ExofsError::PathTooLong
        | ExofsError::OffsetOverflow
 => FsBridgeError::Invalid,
        ExofsError::NoMemory => FsBridgeError::NoMemory,
        ExofsError::NoSpace => FsBridgeError::NoSpace,
        ExofsError::ObjectAlreadyExists => FsBridgeError::Exists,
        ExofsError::IoError
        | ExofsError::NvmeFlushFailed
        | ExofsError::PartialWrite
 => FsBridgeError::Io,
        _ => FsBridgeError::Io,
    }
}

/// Converts a `Result<i64, FsBridgeError>` to a syscall return code.
#[inline(always)]
pub fn bridge_result(r: Result<i64, FsBridgeError>) -> i64 {
    match r {
        Ok(n) => n,
        Err(e) => e.to_errno(),
    }
}
