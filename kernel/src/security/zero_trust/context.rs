//! # security/zero_trust/context.rs — How much a process is trusted, and what it may no longer do

/// Trust level of a thread.
/// Order: System > Kernel > Trusted > Normal > Restricted > Untrusted
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
pub enum TrustLevel {
    /// Completely untrusted thread (strict sandbox).
    Untrusted = 0,
    /// Restricted thread (active pledge, limited syscalls).
    Restricted = 1,
    /// Normal thread (standard user application).
    Normal = 2,
    /// Trusted thread (verified system service).
    Trusted = 3,
    /// Kernel thread.
    Kernel = 4,
    /// System thread (init, critical driver).
    System = 5,
}

/// Restriction flags.
pub mod restriction_flags {
    /// Restrict: limited syscalls (active pledge).
    pub const PLEDGE_ACTIVE: u64 = 1 << 0;
    /// Restrict: no network.
    pub const NO_NETWORK: u64 = 1 << 1;
    /// Restrict: no file access outside tmpfs.
    pub const NO_FS: u64 = 1 << 2;
    /// Restrict: no fork.
    pub const NO_FORK: u64 = 1 << 3;
    /// Restrict: no exec.
    pub const NO_EXEC: u64 = 1 << 4;
    /// Restrict: full sandbox (seccomp-like).
    pub const SANDBOX_FULL: u64 = 1 << 5;
    /// Restrict: read-only FS.
    pub const FS_READONLY: u64 = 1 << 6;
    /// Restrict: no process creation.
    pub const NO_PROCESS_CREATE: u64 = 1 << 7;
    /// Restrict: no abstract AF_UNIX namespace (`sun_path[0] == 0`) — S3.
    pub const NO_UNIX_ABSTRACT: u64 = 1 << 8;
    /// Restrict: no runtime `dlopen()` in `ld-exo.so` — S2.
    pub const NO_DLOPEN: u64 = 1 << 9;
    /// Restrict: no direct IPC to critical Ring 1 services (`exo compat run`) — S2.
    pub const NO_RING1_CRITICAL_IPC: u64 = 1 << 10;
    /// Restrict: no AF_INET / AF_INET6 sockets when `INET` promise is absent — S3.
    pub const NO_INET: u64 = 1 << 11;
    /// Its next call waits until `exo_shield` has looked at what it does (`security/activity`).
    pub const AWAITS_A_LOOK: u64 = 1 << 12;
}
