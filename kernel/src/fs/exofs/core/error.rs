// kernel/src/fs/exofs/core/error.rs
//
// ═══════════════════════════════════════════════════════════════════════════════
// ExofsError — internal ExoFS errors + mapping to VFS FsError
// Ring 0 · no_std · Exo-OS
// ═══════════════════════════════════════════════════════════════════════════════

use core::fmt;
// FsError — VFS stub type (crate::fs::core not yet created)
#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FsError {
    NoMemory,
    NoSpace,
    IoError,
    Corrupt,
    NotFound,
    AlreadyExists,
    InvalidArgument,
    NameTooLong,
    Loop,
    NotEmpty,
    NotDir,
    PermissionDenied,
    NotSupported,
    Busy,
    InternalError,
}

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

/// Conversion ExofsError -> FsError (VFS interface).
impl From<ExofsError> for FsError {
    fn from(e: ExofsError) -> Self {
        match e {
            ExofsError::NoMemory => FsError::NoMemory,
            ExofsError::NoSpace => FsError::NoSpace,
            ExofsError::IoError => FsError::IoError,
            ExofsError::PartialWrite => FsError::IoError,
            ExofsError::OffsetOverflow => FsError::IoError,
            ExofsError::InvalidMagic => FsError::Corrupt,
            ExofsError::ChecksumMismatch => FsError::Corrupt,
            ExofsError::IncompatibleVersion => FsError::NotSupported,
            ExofsError::CorruptedStructure => FsError::Corrupt,
            ExofsError::CorruptedChain => FsError::Corrupt,
            ExofsError::ObjectNotFound => FsError::NotFound,
            ExofsError::BlobNotFound => FsError::NotFound,
            ExofsError::ObjectAlreadyExists => FsError::AlreadyExists,
            ExofsError::WrongObjectKind => FsError::InvalidArgument,
            ExofsError::WrongObjectClass => FsError::InvalidArgument,
            ExofsError::InvalidPathComponent => FsError::InvalidArgument,
            ExofsError::PathTooLong => FsError::NameTooLong,
            ExofsError::TooManySymlinks => FsError::Loop,
            ExofsError::DirectoryNotEmpty => FsError::NotEmpty,
            ExofsError::NotADirectory => FsError::NotDir,
            ExofsError::PermissionDenied => FsError::PermissionDenied,
            ExofsError::QuotaExceeded => FsError::NoSpace,
            ExofsError::SecretBlobIdLeakPrevented => FsError::PermissionDenied,
            ExofsError::NoValidEpoch => FsError::Corrupt,
            ExofsError::EpochFull => FsError::NoSpace,
            ExofsError::CommitInProgress => FsError::Busy,
            ExofsError::GcQueueFull => FsError::NoMemory,
            ExofsError::RefCountUnderflow => FsError::InternalError,
            ExofsError::NotSupported => FsError::NotSupported,
            ExofsError::InvalidArgument => FsError::InvalidArgument,
            ExofsError::InternalError => FsError::InternalError,
            ExofsError::DirtyDataLoss(_) => FsError::InternalError,
            ExofsError::AlreadyMounted => FsError::InvalidArgument,
            ExofsError::DiskTooSmall { .. } => FsError::InvalidArgument,
            ExofsError::RecoveryFailed => FsError::Corrupt,
            _ => FsError::InternalError,
        }
    }
}

/// Standard result type for all ExoFS functions.
pub type ExofsResult<T> = Result<T, ExofsError>;

// ─────────────────────────────────────────────────────────────────────────────
// Categories and severity
// ─────────────────────────────────────────────────────────────────────────────

/// Error category for routing / logging / alerting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorCategory {
    /// Resource error (memory, disk space).
    Resource,
    /// Hardware or driver I/O error.
    Io,
    /// On-disk corruption detected.
    Corruption,
    /// Logic error / invalid parameter.
    Logic,
    /// Security / access error.
    Security,
    /// Concurrency conflict (retryable).
    Concurrency,
    /// Internal error / kernel bug.
    Internal,
}

/// Error severity for system logging.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ErrorSeverity {
    /// Informational — non-blocking.
    Info,
    /// Warning — degraded operation but continuable.
    Warning,
    /// Error — operation failed, filesystem intact.
    Error,
    /// Fatal — corruption or bug; filesystem must be unmounted.
    Fatal,
}

impl ExofsError {
    /// Semantic category of this error.
    pub fn category(self) -> ErrorCategory {
        match self {
            Self::NoMemory | Self::NoSpace | Self::EpochFull | Self::GcQueueFull => {
                ErrorCategory::Resource
            }

            Self::IoError | Self::PartialWrite | Self::OffsetOverflow => ErrorCategory::Io,

            Self::InvalidMagic
            | Self::ChecksumMismatch
            | Self::CorruptedStructure
            | Self::CorruptedChain
            | Self::RefCountUnderflow => ErrorCategory::Corruption,

            Self::ObjectNotFound
            | Self::BlobNotFound
            | Self::ObjectAlreadyExists
            | Self::WrongObjectKind
            | Self::WrongObjectClass
            | Self::InvalidPathComponent
            | Self::PathTooLong
            | Self::TooManySymlinks
            | Self::DirectoryNotEmpty
            | Self::NotADirectory
            | Self::InvalidArgument
            | Self::NotSupported
            | Self::IncompatibleVersion => ErrorCategory::Logic,

            Self::PermissionDenied | Self::QuotaExceeded | Self::SecretBlobIdLeakPrevented => {
                ErrorCategory::Security
            }

            Self::CommitInProgress => ErrorCategory::Concurrency,

            Self::NoValidEpoch | Self::InternalError => ErrorCategory::Internal,

            _ => ErrorCategory::Internal,
        }
    }

    /// Severity of this error.
    pub fn severity(self) -> ErrorSeverity {
        match self.category() {
            ErrorCategory::Corruption | ErrorCategory::Internal => ErrorSeverity::Fatal,
            ErrorCategory::Io => ErrorSeverity::Error,
            ErrorCategory::Concurrency | ErrorCategory::Resource => ErrorSeverity::Warning,
            ErrorCategory::Logic | ErrorCategory::Security => ErrorSeverity::Info,
        }
    }

    /// True if the error is fatal: the filesystem must be unmounted.
    ///
    /// On-disk corruption, kernel bug, ref_count underflow.
    #[inline]
    pub fn is_fatal(self) -> bool {
        self.severity() == ErrorSeverity::Fatal
    }

    /// True if the error is transient and the operation can be retried.
    #[inline]
    pub fn is_transient(self) -> bool {
        matches!(
            self,
            Self::CommitInProgress | Self::GcQueueFull | Self::NoMemory
        )
    }

    /// True if the error suggests a retry (subset of is_transient).
    #[inline]
    pub fn suggests_retry(self) -> bool {
        self.is_transient()
    }

    /// True if the error is due to on-disk corruption.
    #[inline]
    pub fn is_corruption(self) -> bool {
        self.category() == ErrorCategory::Corruption
    }

    /// True if the error is a security / capability error.
    #[inline]
    pub fn is_security(self) -> bool {
        self.category() == ErrorCategory::Security
    }

    /// True if the error indicates resource exhaustion (space, memory).
    #[inline]
    pub fn is_resource_exhausted(self) -> bool {
        self.category() == ErrorCategory::Resource
    }

    /// Recommended log level for this error (kernel log).
    ///
    /// 0=debug, 1=info, 2=warn, 3=error, 4=crit
    pub fn log_level(self) -> u8 {
        match self.severity() {
            ErrorSeverity::Info => 1,
            ErrorSeverity::Warning => 2,
            ErrorSeverity::Error => 3,
            ErrorSeverity::Fatal => 4,
        }
    }

    /// Returns an approximate corresponding POSIX errno (negative).
    pub fn to_posix_errno(self) -> i32 {
        match self {
            Self::NoMemory => -12,                  // ENOMEM
            Self::NoSpace => -28,                   // ENOSPC
            Self::IoError => -5,                    // EIO
            Self::PartialWrite => -5,               // EIO
            Self::OffsetOverflow => -75,            // EOVERFLOW
            Self::InvalidMagic => -5,               // EIO
            Self::ChecksumMismatch => -5,           // EIO
            Self::IncompatibleVersion => -95,       // EOPNOTSUPP
            Self::CorruptedStructure => -5,         // EIO
            Self::CorruptedChain => -5,             // EIO
            Self::ObjectNotFound => -2,             // ENOENT
            Self::BlobNotFound => -2,               // ENOENT
            Self::ObjectAlreadyExists => -17,       // EEXIST
            Self::WrongObjectKind => -22,           // EINVAL
            Self::WrongObjectClass => -22,          // EINVAL
            Self::InvalidPathComponent => -22,      // EINVAL
            Self::PathTooLong => -36,               // ENAMETOOLONG
            Self::TooManySymlinks => -40,           // ELOOP
            Self::DirectoryNotEmpty => -39,         // ENOTEMPTY
            Self::NotADirectory => -20,             // ENOTDIR
            Self::PermissionDenied => -13,          // EACCES
            Self::QuotaExceeded => -122,            // EDQUOT
            Self::SecretBlobIdLeakPrevented => -13, // EACCES
            Self::NoValidEpoch => -5,               // EIO
            Self::EpochFull => -28,                 // ENOSPC
            Self::CommitInProgress => -11,          // EAGAIN
            Self::GcQueueFull => -12,               // ENOMEM
            Self::RefCountUnderflow => -5,          // EIO (BUG)
            Self::NotSupported => -95,              // EOPNOTSUPP
            Self::InvalidArgument => -22,           // EINVAL
            Self::InternalError => -5,              // EIO (BUG)
            _ => -5,                                // EIO (unknown)
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// ExofsError — additional utility methods
// ─────────────────────────────────────────────────────────────────────────────

impl ExofsError {
    /// Short machine-readable textual name for logging and metrics.
    ///
    /// Exhaustive coverage of all variants — must stay synchronized
    /// with the enum.
    pub fn name(self) -> &'static str {
        match self {
            Self::NoMemory => "no_memory",
            Self::NoSpace => "no_space",
            Self::IoError => "io_error",
            Self::PartialWrite => "partial_write",
            Self::OffsetOverflow => "offset_overflow",
            Self::InvalidMagic => "invalid_magic",
            Self::ChecksumMismatch => "checksum_mismatch",
            Self::IncompatibleVersion => "incompatible_version",
            Self::CorruptedStructure => "corrupted_structure",
            Self::CorruptedChain => "corrupted_chain",
            Self::ObjectNotFound => "object_not_found",
            Self::BlobNotFound => "blob_not_found",
            Self::ObjectAlreadyExists => "object_already_exists",
            Self::WrongObjectKind => "wrong_object_kind",
            Self::WrongObjectClass => "wrong_object_class",
            Self::InvalidPathComponent => "invalid_path_component",
            Self::PathTooLong => "path_too_long",
            Self::TooManySymlinks => "too_many_symlinks",
            Self::DirectoryNotEmpty => "directory_not_empty",
            Self::NotADirectory => "not_a_directory",
            Self::PermissionDenied => "permission_denied",
            Self::QuotaExceeded => "quota_exceeded",
            Self::SecretBlobIdLeakPrevented => "secret_blob_id_leak",
            Self::NoValidEpoch => "no_valid_epoch",
            Self::EpochFull => "epoch_full",
            Self::CommitInProgress => "commit_in_progress",
            Self::GcQueueFull => "gc_queue_full",
            Self::RefCountUnderflow => "ref_count_underflow",
            Self::NotSupported => "not_supported",
            Self::InvalidArgument => "invalid_argument",
            Self::InternalError => "internal_error",
            _ => "unknown",
        }
    }

    /// True if the operation can be retried after a short delay.
    ///
    /// Caller-facing semantic alias of `is_transient()`.
    #[inline]
    pub fn is_retryable(self) -> bool {
        self.is_transient()
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// ExofsErrorContext — error augmented with context information
// ─────────────────────────────────────────────────────────────────────────────

/// ExoFS error enriched with minimal context (source line number + free-form info).
///
/// Used for detailed error reports sent to userspace
/// via kernel logging mechanisms. The struct is intentionally small
/// to minimize stack pressure.
#[derive(Copy, Clone, Debug)]
pub struct ExofsErrorContext {
    /// Base error.
    pub error: ExofsError,
    /// Source line (`line!()` macro) to quickly locate the caller.
    pub file_line: u32,
    /// Free-form info: for example the involved object ID, or a tag value.
    pub extra: u64,
}

impl ExofsErrorContext {
    /// Constructs an error context.
    #[inline]
    pub const fn new(error: ExofsError, file_line: u32, extra: u64) -> Self {
        Self {
            error,
            file_line,
            extra,
        }
    }

    /// Fast construction without extra info.
    #[inline]
    pub const fn simple(error: ExofsError, file_line: u32) -> Self {
        Self {
            error,
            file_line,
            extra: 0,
        }
    }

    /// Returns the base error.
    #[inline]
    pub fn error(&self) -> ExofsError {
        self.error
    }

    /// Converts to POSIX errno.
    #[inline]
    pub fn to_posix_errno(&self) -> i32 {
        self.error.to_posix_errno()
    }

    /// True if the operation can be retried.
    #[inline]
    pub fn is_retryable(&self) -> bool {
        self.error.is_retryable()
    }

    /// Semantic category of the error.
    #[inline]
    pub fn category(&self) -> ErrorCategory {
        self.error.category()
    }
}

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
