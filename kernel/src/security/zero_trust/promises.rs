//! What a program says that it will still need (`pledge`). `process_state.rs` turns the rest into restrictions.

/// Basic I/O operations: read, write, recvfrom, sendto, etc.
pub const STDIO: u64 = 1 << 0;
/// File read (open in read mode, stat, etc.).
pub const RPATH: u64 = 1 << 1;
/// File write (open in write mode).
pub const WPATH: u64 = 1 << 2;
/// File creation (creat, unlink, rename, etc.).
pub const CPATH: u64 = 1 << 3;
/// Access to /tmp.
pub const TMPPATH: u64 = 1 << 4;
/// TCP/UDP sockets.
pub const INET: u64 = 1 << 5;
/// Unix Domain sockets.
pub const UNIX: u64 = 1 << 6;
/// DNS resolution.
pub const DNS: u64 = 1 << 7;
/// Read /etc/passwd and /etc/group.
pub const GETPW: u64 = 1 << 8;
/// Child process creation.
pub const PROC: u64 = 1 << 9;
/// execve().
pub const EXEC: u64 = 1 << 10;
/// setuid/setgid/getuid/getgid/etc.
pub const ID: u64 = 1 << 11;
/// Routing table management.
pub const ROUTE: u64 = 1 << 12;
/// Shared memory.
pub const SHM: u64 = 1 << 13;
/// Signal management (sigaction, sigprocmask, etc.).
pub const SIGNAL: u64 = 1 << 14;
/// ioctl calls limited to terminals.
pub const TTY: u64 = 1 << 15;
/// Futex operations (userspace mutexes).
pub const FUTEX: u64 = 1 << 16;
/// Explicit opt-in for Linux abstract AF_UNIX sockets (`sun_path[0] == 0`).
/// Denied by default for pledged processes (S3).
pub const UNIX_ABSTRACT: u64 = 1 << 17;
/// Explicit opt-in for dynamic library loading (`dlopen`) under `ld-exo.so` (S2).
pub const DLOPEN: u64 = 1 << 18;
/// All privileges (no restrictions).
pub const UNRESTRICTED: u64 = !0u64;
