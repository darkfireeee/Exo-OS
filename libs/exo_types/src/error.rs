// libs/exo-types/src/error.rs
//
// File    : libs/exo_types/src/error.rs
// Role    : ExoError — unified error codes across all rings.
//
// SOURCE OF TRUTH: ExoOS_Architecture_v7.md, ExoOS_Kernel_Types_v10.md

/// Unified ExoOS error codes — valid in Ring 0, Ring 1, and Ring 3.
///
/// Partially POSIX compatible: codes ≥ 1024 are ExoOS extensions.
#[repr(i32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExoError {
    // ─── Success ──────────────────────────────────────────────────────────
    /// No error.
    Ok = 0,

    // ─── Standard POSIX ───────────────────────────────────────────────────
    /// Operation not permitted.
    PermissionDenied = 1, // EPERM
    /// No such file or directory.
    NotFound = 2, // ENOENT
    /// I/O error.
    Io = 5, // EIO
    /// Invalid argument.
    InvalidArg = 22, // EINVAL
    /// No space left on device.
    NoSpace = 28, // ENOSPC
    /// Value out of range.
    Overflow = 75, // EOVERFLOW
    /// Not implemented.
    NotImplemented = 38, // ENOSYS
    /// Resource temporarily unavailable.
    Again = 11, // EAGAIN
    /// Out of memory.
    OutOfMemory = 12, // ENOMEM
    /// Too many open files.
    TooManyFiles = 24, // EMFILE
    /// File too large.
    FileTooLarge = 27, // EFBIG
    /// File table overflow.
    TableFull = 23, // ENFILE

    // ─── ExoOS Extensions (≥ 1024) ────────────────────────────────────────
    /// Invalid or revoked CapToken.
    CapInvalid = 1024,
    /// CapToken type mismatch.
    CapTypeMismatch = 1025,
    /// Unknown ObjectId in ExoFS.
    ObjectNotFound = 1026,
    /// Unknown ExoFS syscall (number out of 500-519 range).
    InvalidSyscall = 1027,
    /// Offset outside ExoFS object bounds.
    OffsetOverflow = 1028,
    /// PCI BDF already claimed (CORR-32).
    AlreadyClaimed = 1029,
    /// Physical region not in the MMIO whitelist.
    NotInHardwareRegion = 1030,
    /// Physical address is RAM (forbidden for MMIO claim).
    PhysIsRam = 1031,
    /// Driver claim table full.
    ClaimTableFull = 1032,
    /// Ring 1 server not yet available (starting up).
    ServiceNotReady = 1033,
    /// Timeout expired (ExoPhoenix freeze timeout — CORR-37).
    Timeout = 1034,
    /// Quota exceeded (ExoFS — CORR-47).
    QuotaExceeded = 1035,
    /// Secret ObjectId — get_content_hash operation denied (S-09).
    SecretObject = 1036,
}

impl ExoError {
    /// Returns `true` if this is a success.
    #[inline(always)]
    pub fn is_ok(self) -> bool {
        self == ExoError::Ok
    }
}
