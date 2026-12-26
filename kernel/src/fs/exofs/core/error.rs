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
    /// Chained EpochRoot page: invalid magic or checksum (rule CHAIN-01).
    CorruptedChain,

    // ── Objects ──────────────────────────────────────────────────────────────
    /// ObjectId not found in table.
    ObjectNotFound,
    /// BlobId not found in registry.
    BlobNotFound,
    /// Object already exists (duplicate).
    ObjectAlreadyExists,
    /// Incompatible object kind for the requested operation.
    WrongObjectKind,
    /// Incompatible object class (e.g., write on immutable Class1).
    WrongObjectClass,

    // ── Paths ────────────────────────────────────────────────────────────────
    /// Invalid path component (too long, forbidden character).
    InvalidPathComponent,
    /// Path too long (> PATH_MAX).
    PathTooLong,
    /// Symlink depth exceeded (> SYMLINK_MAX_DEPTH).
    TooManySymlinks,
    /// Directory is not empty.
    DirectoryNotEmpty,
    /// Target is not a directory.
    NotADirectory,

    // ── Security / Capabilities ──────────────────────────────────────────────
    /// Invalid or revoked CapToken.
    PermissionDenied,
    /// Capability quota exceeded.
    QuotaExceeded,
    /// Attempt to expose the BlobId of a Secret (rule SEC-07).
    SecretBlobIdLeakPrevented,

    // ── Epoch ────────────────────────────────────────────────────────────────
    /// No valid Epoch found during recovery.
    NoValidEpoch,
    /// Epoch full (> EPOCH_MAX_OBJECTS).
    EpochFull,
    /// Commit conflict (EPOCH_COMMIT_LOCK held).
    CommitInProgress,

    // ── GC ───────────────────────────────────────────────────────────────────
    /// GC grey queue full (> GC_MAX_GREY_QUEUE).
    GcQueueFull,
    /// ref_count underflow detected (rule REFCNT-01 — normally panics).
    RefCountUnderflow,

    // ── Generic ──────────────────────────────────────────────────────────────
    /// Unsupported operation.
    NotSupported,
    /// Invalid argument passed to function.
    InvalidArgument,
    /// Object too large (exceeds kind limit).
    ObjectTooLarge,
    /// Unexpected internal error (kernel bug).
    InternalError,
    /// Attempt to flush cache while N dirty entries have not been
    /// written to disk — use `collect_dirty()` + `mark_clean()` first.
    DirtyDataLoss(usize),

    // ── Mount / Boot ─────────────────────────────────────────────────────────
    /// ExoFS is already initialized (duplicate call to exofs_init).
    AlreadyMounted,
    /// Disk is too small to hold minimal ExoFS structures.
    DiskTooSmall { actual: u64, minimum: u64 },
    /// Boot recovery sequence failed (no recoverable epoch).
    RecoveryFailed,

    // ── Corruption / Integrity ───────────────────────────────────────────────
    /// Generic corruption detected.
    Corrupt,
    /// Corrupted filesystem (critical level).
    CorruptFilesystem,
    /// Invalid magic number (generic variant).
    BadMagic,
    /// Magic number does not match.
    MagicMismatch,
    /// Computed BlobId != stored BlobId.
    BlobIdMismatch,
    /// Invalid data hash.
    DataHashMismatch,

    // ── Overflows / Bounds ───────────────────────────────────────────────────
    /// Generic arithmetic overflow.
    Overflow,
    /// Arithmetic underflow.
    Underflow,
    /// Unexpected end of file.
    EndOfFile,
    /// Unexpected end of file during read.
    UnexpectedEof,
    /// Inline size exceeded.
    InlineTooLarge,
    /// Invalid size for operation.
    InvalidSize,
    /// Short partial write.
    ShortWrite,

    // ── Objects / Types ──────────────────────────────────────────────────────
    /// Object already exists.
    AlreadyExists,
    /// Incompatible object kind for operation.
    InvalidObjectKind,
    /// Invalid object class.
    InvalidObjectClass,
    /// Invalid internal state.
    InvalidState,
    /// Module or component already initialized.
    AlreadyInitialized,
    /// Resource unavailable.
    Resource,
    /// Object not found (generic variant).
    NotFound,
    /// Concurrency / access conflict.
    Concurrency,
    /// Buffer full.
    BufferFull,
    /// I/O error (alias of IoError).
    IoFailed,
    /// Decompression error.
    DecompressError,
    /// Logic error (kernel bug).
    Logic,
    /// Subsystem shutdown in progress.
    Shutdown,
    /// Pin count exceeded.
    TooManyPins,
    /// Invalid pin.
    InvalidPin,

    // ── Epoch ────────────────────────────────────────────────────────────────
    /// Invalid epoch ID.
    InvalidEpochId,
    /// Epoch counter overflow.
    EpochOverflow,
    /// Epoch sequence violation.
    EpochSequenceViolation,
    /// Epoch in the future (skewed clock).
    FutureEpoch,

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
            Self::CorruptedChain => write!(f, "exofs: corrupted page chain"),
            Self::ObjectNotFound => write!(f, "exofs: object not found"),
            Self::BlobNotFound => write!(f, "exofs: blob not found"),
            Self::ObjectAlreadyExists => write!(f, "exofs: object already exists"),
            Self::WrongObjectKind => write!(f, "exofs: wrong object kind"),
            Self::WrongObjectClass => write!(f, "exofs: wrong object class"),
            Self::InvalidPathComponent => write!(f, "exofs: invalid path component"),
            Self::PathTooLong => write!(f, "exofs: path too long"),
            Self::TooManySymlinks => write!(f, "exofs: too many symlinks"),
            Self::DirectoryNotEmpty => write!(f, "exofs: directory not empty"),
            Self::NotADirectory => write!(f, "exofs: not a directory"),
            Self::PermissionDenied => write!(f, "exofs: permission denied"),
            Self::QuotaExceeded => write!(f, "exofs: quota exceeded"),
            Self::SecretBlobIdLeakPrevented => write!(f, "exofs: secret blob-id protected"),
            Self::NoValidEpoch => write!(f, "exofs: no valid epoch found"),
            Self::EpochFull => write!(f, "exofs: epoch full"),
            Self::CommitInProgress => write!(f, "exofs: commit in progress"),
            Self::GcQueueFull => write!(f, "exofs: GC grey queue full"),
            Self::RefCountUnderflow => write!(f, "exofs: ref_count underflow (BUG)"),
            Self::NotSupported => write!(f, "exofs: not supported"),
            Self::InvalidArgument => write!(f, "exofs: invalid argument"),
            Self::ObjectTooLarge => write!(f, "exofs: object too large"),
            Self::InternalError => write!(f, "exofs: internal error"),
            Self::DirtyDataLoss(n) => write!(
                f,
                "exofs: flush_all() would lose {n} dirty blobs — flush to disk first"
            ),
            Self::AlreadyMounted => write!(f, "exofs: already mounted"),
            Self::DiskTooSmall { actual, minimum } => write!(
                f,
                "exofs: disk too small ({actual} bytes < minimum {minimum} bytes)"
            ),
            Self::RecoveryFailed => write!(f, "exofs: recovery failed"),
            _ => write!(f, "exofs: error"),
        }
    }
}

/// Standard result type for all ExoFS functions.
pub type ExofsResult<T> = Result<T, ExofsError>;

// ─────────────────────────────────────────────────────────────────────────────
// ExofsErrorContext — error augmented with context information
// ─────────────────────────────────────────────────────────────────────────────

/// Convenience macro to create an `ExofsErrorContext` with the current line.
#[macro_export]
macro_rules! exofs_err {
    ($e:expr) => {
        $crate::fs::exofs::core::error::ExofsErrorContext::simple($e, line!())
    };
    ($e:expr, $extra:expr) => {
        $crate::fs::exofs::core::error::ExofsErrorContext::new($e, line!(), $extra as u64)
    };
}
