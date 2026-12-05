// libs/exo-types/src/pollfd.rs
//
// File    : libs/exo_types/src/pollfd.rs
// Role    : PollFd — Linux ABI for poll(2) — GI-01 Step 7.
//
// SOURCE OF TRUTH: ExoFS_Translation_Layer_v5_FINAL.md §1.1

/// Descriptor for `poll(2)` — exact Linux ABI (8 bytes).
///
/// `events` and `revents` use the standard POLL* constants.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct PollFd {
    /// File descriptor to monitor.
    pub fd: u32,
    /// Requested events (IN, OUT, ERR...).
    pub events: u16,
    /// Events returned by the kernel (populated on return from poll).
    pub revents: u16,
}

const _: () = assert!(core::mem::size_of::<PollFd>() == 8);

// ─── Standard poll event constants ────────────────────────────────────────────
impl PollFd {
    /// Data available for reading.
    pub const POLLIN: u16 = 0x0001;
    /// Urgent data available (OOB).
    pub const POLLPRI: u16 = 0x0002;
    /// Ready for writing.
    pub const POLLOUT: u16 = 0x0004;
    /// Error condition.
    pub const POLLERR: u16 = 0x0008;
    /// Connection closed.
    pub const POLLHUP: u16 = 0x0010;
    /// Invalid descriptor.
    pub const POLLNVAL: u16 = 0x0020;
    /// Peer closed the socket (read-only).
    pub const POLLRDHUP: u16 = 0x2000;
}
