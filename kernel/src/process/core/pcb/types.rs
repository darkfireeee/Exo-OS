//! # process/core/pcb/types.rs — Types and flags for ProcessControlBlock
//!
//! Defines the ProcessState state machine, process flags,
//! POSIX identifiers (Credentials), and fundamental constants.

use alloc::alloc::{alloc, Layout};
use alloc::boxed::Box;

pub fn try_box_new<T>(value: T) -> Option<Box<T>> {
    let layout = Layout::new::<T>();
    if layout.size() == 0 {
        return None;
    }

    // SAFETY: `layout` is built for T; null is handled and the initialized
    // allocation is immediately owned by Box.
    let raw = unsafe { alloc(layout) as *mut T };
    if raw.is_null() {
        return None;
    }
    // SAFETY: `raw` points to a valid allocation for T and is not aliased.
    unsafe {
        raw.write(value);
        Some(Box::from_raw(raw))
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// ProcessState — process state machine
// ─────────────────────────────────────────────────────────────────────────────

/// Process state (distinct from individual thread state).
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
#[repr(u8)]
pub enum ProcessState {
    /// Being created (fork / execve not completed).
    Creating = 0,
    /// At least one active thread.
    Running = 1,
    /// Stopped via SIGSTOP (all threads Stopped).
    Stopped = 3,
    /// exit() called, waiting for waitpid() from parent.
    Zombie = 4,
    /// Resources freed (after reap).
    Dead = 5,
}

// ─────────────────────────────────────────────────────────────────────────────
// ProcessFlags
// ─────────────────────────────────────────────────────────────────────────────

pub mod process_flags {
    /// fork() via copy-on-write (CLONE_VM absent).
    pub const FORKED: u32 = 1 << 0;
    /// execve() performed at least once.
    pub const EXEC_DONE: u32 = 1 << 1;
    /// Session leader process.
    pub const SESSION_LEADER: u32 = 1 << 2;
    /// Undergoing exit — do not send new signals.
    pub const EXITING: u32 = 1 << 4;
    /// It has made at least one process: somebody may have to be told of its end.
    pub const HAS_MADE_CHILDREN: u32 = 1 << 5;
    /// Core dump prohibited (prctl(PR_SET_DUMPABLE, 0)).
    pub const NO_DUMP: u32 = 1 << 7;
    /// Vfork pending — release blocked parent.
    pub const VFORK_DONE: u32 = 1 << 10;
    /// exit_group() in progress — sibling kills preserve primary exit_code.
    pub const GROUP_EXITING: u32 = 1 << 12;
    /// execve() in progress — prevents new threads spawning during image teardown.
    pub const EXECING: u32 = 1 << 13;
    /// FIX-25: Irreversible PR_SET_NO_NEW_PRIVS bit (cannot be cleared once set; inherited on fork/exec).
    pub const NO_NEW_PRIVS: u32 = 1 << 14;
    /// The former program is going away, and does not run any more: the `execve` that has begun succeeds, or it is the end.
    pub const REPLACED: u32 = 1 << 15;
    /// With the one before: what the process is becomes that of the new program. This can only go on, and is never made twice.
    pub const HALF_NEW: u32 = 1 << 16;
}

pub const PROCESS_NAME_LEN: usize = 16;
pub const DEFAULT_UMASK: u32 = 0o022;
/// Default configurable per-process thread quota (S4 Ring 0 DoS/OOM confinement).
pub const DEFAULT_MAX_THREADS_PER_PROCESS: u32 = 256;

// ─────────────────────────────────────────────────────────────────────────────
// Credentials — UID/GID
// ─────────────────────────────────────────────────────────────────────────────

/// Process credentials (cloned across fork, replaced by setuid/setgid).
#[derive(Copy, Clone, Debug)]
#[repr(C)]
pub struct Credentials {
    pub uid: u32,
    pub gid: u32,
    pub euid: u32,
    pub egid: u32,
    pub suid: u32,
    pub sgid: u32,
    pub groups: Groups,
}

/// The other groups of a user.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct Groups {
    count: u32,
    ids: [u32; Self::MAX],
}

impl Groups {
    pub const MAX: usize = 16;
    pub const NONE: Self = Self { count: 0, ids: [0; Self::MAX] };

    /// `None`: too many.
    pub fn new(list: &[u32]) -> Option<Self> {
        let mut ids = [0; Self::MAX];
        ids.get_mut(..list.len())?.copy_from_slice(list);
        Some(Self { count: list.len() as u32, ids })
    }

    pub fn list(&self) -> &[u32] {
        &self.ids[..self.count as usize]
    }
}

/// See `ProcessControlBlock::is_root`.
pub const ROOT_IS_A_USER: bool = cfg!(any(test, feature = "root-session"));

impl Credentials {
    pub const ROOT: Self = Self {
        uid: 0,
        gid: 0,
        euid: 0,
        egid: 0,
        suid: 0,
        sgid: 0,
        groups: Groups::NONE,
    };

    pub fn new(uid: u32, gid: u32) -> Self {
        Self {
            uid,
            gid,
            euid: uid,
            egid: gid,
            suid: uid,
            sgid: gid,
            groups: Groups::NONE,
        }
    }
}
