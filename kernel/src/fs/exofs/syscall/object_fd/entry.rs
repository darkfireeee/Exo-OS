//! # fs/exofs/syscall/object_fd/entry.rs — ExoFS object descriptor entry
//!
//! Representation of an open slot in the flat allocation-free table.

use crate::fs::exofs::core::types::BlobId;
use super::flags as open_flags;

/// Reserved fds: 0 (stdin), 1 (stdout), 2 (stderr), 3 (exofs-ctrl).
pub const FD_RESERVED: u32 = 4;
/// Number of slots actually allocated in the static table.
pub const MAX_FDS: usize = 4096;
/// Maximum inclusive fd.
pub const FD_MAX: u32 = FD_RESERVED + MAX_FDS as u32 - 1;
/// Free slot marker.
pub const SLOT_FREE: u32 = u32::MAX;

#[inline]
pub fn current_owner_pid() -> u64 {
    #[cfg(target_os = "none")]
    {
        crate::syscall::fast_path::syscall_current_pid() as u64
    }
    #[cfg(not(target_os = "none"))]
    {
        0
    }
}

#[inline]
pub fn owner_matches(entry: ObjectFdEntry, owner_pid: u64) -> bool {
    #[cfg(target_os = "none")]
    {
        owner_pid == 0 || owner_pid == 1 || entry.owner_uid == 0 || entry.owner_uid == owner_pid
    }
    #[cfg(not(target_os = "none"))]
    {
        owner_pid == 0 || entry.owner_uid == 0 || entry.owner_uid == owner_pid
    }
}

/// An open ExoFS file descriptor.
#[derive(Clone, Copy)]
pub struct ObjectFdEntry {
    /// Fd number (= index + FD_RESERVED).
    pub fd: u32,
    /// Canonical fd holding the shared open-file-description state.
    pub shared_fd: u32,
    /// BlobId of the associated blob.
    pub blob_id: BlobId,
    /// Open flags (O_RDONLY, O_WRONLY, O_RDWR, ...).
    pub flags: u32,
    /// Current read/write cursor.
    pub cursor: u64,
    /// Known blob size in bytes (0 = unknown).
    pub size: u64,
    /// Reference count (fork/dup).
    pub ref_count: u32,
    /// Epoch at open time.
    pub epoch_id: u64,
    /// Caller uid (for subsequent permission checks).
    pub owner_uid: u64,
    /// What the file looked like before it could be changed (`security/activity`). `None`: nobody asks.
    pub was: Option<u16>,
    /// Said by the entry of the parent when the name was opened: the content is never asked.
    pub is_folder: bool,
    /// Number of the open file, that `dup` and `fork` share and that no other open file gets. `flock` is its own.
    pub description: u64,
    /// `flock` has locked it once: its locks go when its last descriptor does.
    pub is_flocked: bool,
}

impl ObjectFdEntry {
    pub const fn empty() -> Self {
        Self {
            fd: SLOT_FREE,
            shared_fd: SLOT_FREE,
            blob_id: BlobId([0u8; 32]),
            flags: 0,
            cursor: 0,
            size: 0,
            ref_count: 0,
            epoch_id: 0,
            owner_uid: 0,
            was: None,
            is_folder: false,
            description: 0,
            is_flocked: false,
        }
    }

    #[inline]
    pub fn is_free(&self) -> bool {
        self.fd == SLOT_FREE
    }

    #[inline]
    pub fn can_read(&self) -> bool {
        open_flags::can_read(self.flags)
    }

    #[inline]
    pub fn can_write(&self) -> bool {
        open_flags::can_write(self.flags)
    }

    #[inline]
    pub fn is_canonical(&self) -> bool {
        self.fd == self.shared_fd
    }

    /// Advances the cursor by `n` bytes (saturating).
    #[inline]
    pub fn advance_cursor(&mut self, n: u64) {
        self.cursor = self.cursor.saturating_add(n);
    }
}
