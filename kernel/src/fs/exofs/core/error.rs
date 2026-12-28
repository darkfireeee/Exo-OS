// kernel/src/fs/exofs/core/error.rs
//
// ═══════════════════════════════════════════════════════════════════════════════
// ExofsError — internal ExoFS errors + mapping to VFS FsError
// Ring 0 · no_std · Exo-OS
// ═══════════════════════════════════════════════════════════════════════════════

use core::fmt;

// ─────────────────────────────────────────────────────────────────────────────
// ExofsError
// ─────────────────────────────────────────────────────────────────────────────

/// Internal errors of the ExoFS module.
///
/// All ExoFS kernel functions return `Result<T, ExofsError>`.
/// Conversion to `FsError` (VFS) is provided by `From<ExofsError> for FsError`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExofsError {
    // ── Memory ───────────────────────────────────────────────────────────────
    /// Memory allocation failed (fallible allocator).
    NoMemory,

    // ── Disk ─────────────────────────────────────────────────────────────────
    /// Insufficient disk space.
    NoSpace,
    /// Disk I/O error (read or write failed).
    IoError,
    /// Partial write: bytes_written != expected (rule WRITE-01).
    PartialWrite,
    /// Disk address overflow (checked_add -> None, rule ARITH-01).
    OffsetOverflow,

    // ── Format / Corruption ──────────────────────────────────────────────────
    /// Incorrect magic number in on-disk structure header.
    InvalidMagic,
    /// Invalid Blake3 checksum.
    ChecksumMismatch,
    /// Incompatible format version.
    IncompatibleVersion,
    /// Corrupted on-disk structure (field out of bounds).
    CorruptedStructure,

    // ── Objects ──────────────────────────────────────────────────────────────
    /// ObjectId not found in table.
    ObjectNotFound,
    /// BlobId not found in registry.
    BlobNotFound,
    /// Some pages of this blob have to be read from the disk first. Never told to a program: see `blob_load`.
    PagesAbsent,
    /// Object already exists (duplicate).
    ObjectAlreadyExists,

    // ── Paths ────────────────────────────────────────────────────────────────
    /// Invalid path component (too long, forbidden character).
    InvalidPathComponent,
    /// Path too long (> PATH_MAX).
    PathTooLong,

    // ── Security / Capabilities ──────────────────────────────────────────────
    /// Invalid or revoked CapToken.
    PermissionDenied,
    /// Capability quota exceeded.
    QuotaExceeded,

    /// Somebody else is saving.
    CommitInProgress,


    /// Invalid argument passed to function.
    InvalidArgument,
    /// Unexpected internal error (kernel bug).
    InternalError,

    // ── Mount / Boot ─────────────────────────────────────────────────────────
    /// ExoFS is already initialized (duplicate call to exofs_init).
    AlreadyMounted,
    /// Boot recovery sequence failed (nothing on the disk can be read).
    RecoveryFailed,

    /// Invalid magic number (generic variant).
    BadMagic,

    /// Invalid size for operation.
    InvalidSize,

    /// Invalid internal state.
    InvalidState,
    /// Resource unavailable.
    Resource,


    // ── NVMe / Storage ───────────────────────────────────────────────────────
    /// NVMe flush failed.
    NvmeFlushFailed,
}

impl fmt::Display for ExofsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoMemory => write!(f, "exofs: no memory"),
            Self::NoSpace => write!(f, "exofs: no space"),
            Self::IoError => write!(f, "exofs: I/O error"),
            Self::PartialWrite => write!(f, "exofs: partial write"),
            Self::OffsetOverflow => write!(f, "exofs: disk offset overflow"),
            Self::InvalidMagic => write!(f, "exofs: invalid magic"),
            Self::ChecksumMismatch => write!(f, "exofs: checksum mismatch"),
            Self::IncompatibleVersion => write!(f, "exofs: incompatible version"),
            Self::CorruptedStructure => write!(f, "exofs: corrupted structure"),
            Self::ObjectNotFound => write!(f, "exofs: object not found"),
            Self::BlobNotFound => write!(f, "exofs: blob not found"),
            Self::PagesAbsent => write!(f, "exofs: pages not in memory"),
            Self::ObjectAlreadyExists => write!(f, "exofs: object already exists"),
            Self::InvalidPathComponent => write!(f, "exofs: invalid path component"),
            Self::PathTooLong => write!(f, "exofs: path too long"),
            Self::PermissionDenied => write!(f, "exofs: permission denied"),
            Self::QuotaExceeded => write!(f, "exofs: quota exceeded"),
            Self::CommitInProgress => write!(f, "exofs: commit in progress"),
            Self::InvalidArgument => write!(f, "exofs: invalid argument"),
            Self::InternalError => write!(f, "exofs: internal error"),
            Self::AlreadyMounted => write!(f, "exofs: already mounted"),
            Self::RecoveryFailed => write!(f, "exofs: recovery failed"),
            _ => write!(f, "exofs: error"),
        }
    }
}

/// Standard result type for all ExoFS functions.
pub type ExofsResult<T> = Result<T, ExofsError>;
