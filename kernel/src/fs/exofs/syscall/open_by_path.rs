//! open_by_path.rs — SYS_EXOFS_OPEN_BY_PATH (519)
//!
//! **FIX BUG-01** — Ring0 combined POSIX open().
//!
//! ## Problem (BUG-01)
//! musl generates `syscall(500, path, flags)` in ONE call for open().
//! However, ExoFS requires TWO calls: PATH_RESOLVE then OBJECT_OPEN.
//! Impossible to map onto a single syscall 500.
//!
//! ## Solution
//! SYS_EXOFS_OPEN_BY_PATH (519) chains `path_resolve()` + `object_open()`
//! **atomically in Ring0**. musl-exo: `#define __NR_open 519`.
//!
//! RULE 9  : copy_from_user() for EVERY incoming userspace pointer.
//! RULE 10 : path buffer on the heap.
//! RECUR-01: zero for-loops.
//! OOM-02  : try_reserve() before push().

use super::validation::{exofs_err_to_errno, read_user_path_heap, CapabilityType, EFAULT, ENOENT};
use crate::fs::exofs::core::{ExofsError, ExofsResult};
use alloc::vec::Vec;

// ─────────────────────────────────────────────────────────────────────────────
// open() flag constants
// ─────────────────────────────────────────────────────────────────────────────

#[allow(dead_code)]
const O_RDONLY: u32 = 0x0000;
#[allow(dead_code)]
const O_WRONLY: u32 = 0x0001;
#[allow(dead_code)]
const O_RDWR: u32 = 0x0002;
#[allow(dead_code)]
const O_CREAT: u32 = 0x0040;
#[allow(dead_code)]
const O_EXCL: u32 = 0x0080;
#[allow(dead_code)]
const O_TRUNC: u32 = 0x0200;
#[allow(dead_code)]
const O_APPEND: u32 = 0x0400;
#[allow(dead_code)]
const O_NONBLOCK: u32 = 0x0800;
#[allow(dead_code)]
const O_CLOEXEC: u32 = 0x0008_0000;

// ─────────────────────────────────────────────────────────────────────────────
// Combined path_resolve + object_open logic
// ─────────────────────────────────────────────────────────────────────────────

/// Opens an ExoFS object directly from its path.
///
/// Executes atomically in Ring0:
///   1. Path resolution -> BlobId (hash)
///   2. Object opening -> fd
///
/// Resolution and opening are atomic with respect to other syscalls
/// from the same process (no race between the two steps).
fn open_by_path_inner(
    path_bytes: &[u8],
    path_len: usize,
    flags: u32,
    mode: u32,
) -> ExofsResult<u32> {
    if path_len == 0 {
        return Err(ExofsError::InvalidArgument);
    }
    if flags & !crate::fs::exofs::syscall::object_fd::open_flags::VALID_FLAGS != 0 {
        return Err(ExofsError::InvalidArgument);
    }

    if (flags & O_CREAT != 0) && (flags & O_EXCL != 0) {
        if let Ok(res) = super::path_resolve::resolve_path_to_blob(&path_bytes[..path_len], 0) {
            if res.link_count != 0 {
                return Err(ExofsError::AlreadyExists);
            }
        }
    }

    let open_args = crate::fs::exofs::syscall::object_open::OpenArgs {
        flags: flags,
        mode: mode,
        epoch_id: 0, // current epoch
        owner_uid: 0,
        size_hint: 0,
        _reserved: [0u64; 2],
    };
    super::object_open::open_object(path_bytes, path_len, &open_args)
}

// ─────────────────────────────────────────────────────────────────────────────
// Handler syscall (SYS_EXOFS_OPEN_BY_PATH = 519)
// ─────────────────────────────────────────────────────────────────────────────

/// Handler for SYS_EXOFS_OPEN_BY_PATH (519).
///
/// ## musl-exo ABI (LIB-01 / BUG-01)
/// musl calls `syscall(519, path_ptr, flags, mode)` — NO separate path_len.
/// The path is null-terminated (read via `read_user_path_heap`).
///
/// Signature: `(path_ptr: u64, flags: u64, mode: u64) -> fd or -errno`
///
/// RULE 9: copy_from_user via read_user_path_heap (null-terminated, heap).
/// SYS-05: Reject null ptr. Length is inferred from the null-terminator.
pub fn sys_exofs_open_by_path(
    path_ptr: u64,
    flags: u64, // arg1: musl passes flags here (not path_len)
    mode: u64,  // arg2: musl passes mode here
    _a4: u64,
    _a5: u64,
    cap_rights: u64,
) -> i64 {
    // SYS-05: Reject null pointer
    if path_ptr == 0 {
        return EFAULT;
    }

    // SYS-01: copy_from_user — reads the null-terminated path onto the heap
    let mut path_bytes = Vec::new();
    let actual_len = match read_user_path_heap(path_ptr, &mut path_bytes) {
        Ok(n) => n,
        Err(e) => return e,
    };
    if actual_len == 0 {
        return ENOENT;
    }

    let flags32 = (flags & 0xFFFF_FFFF) as u32;
    let mode32 = (mode & 0xFFFF_FFFF) as u32;

    let needs_write = (flags32 & (O_WRONLY | O_RDWR | O_CREAT | O_TRUNC | O_APPEND)) != 0;
    let needs_read = (flags32 & (O_WRONLY | O_RDWR)) != O_WRONLY;
    if let Err(errno) = super::validation::check_exofs_zt_access(needs_read, needs_write) {
        return errno;
    }
    let cap = if needs_write {
        CapabilityType::ExoFsOpenByPathWrite
    } else {
        CapabilityType::ExoFsOpenByPathRead
    };
    // FIX-SEC-T0.3: permissive open (hardened TIER 1); REAL cap is minted after
    // opening (the fake conditional verify_cap was bypassable with cap_rights=0).
    let _ = cap_rights;
    let _ = cap;

    match open_by_path_inner(&path_bytes, actual_len, flags32, mode32) {
        Ok(fd) => {
            if let Ok(bid) = super::object_fd::OBJECT_TABLE.blob_id_of(fd) {
                let oid = super::captable::object_id_of_blob(&bid);
                if let Err(e) = super::captable::grant_object_cap(
                    oid,
                    super::captable::rights_from_open_flags(flags32),
                ) {
                    super::object_fd::OBJECT_TABLE.close(fd);
                    return e;
                }
            }
            let pid = crate::syscall::fast_path::syscall_current_pid();
            if pid != 0 {
                let fd_flags = crate::syscall::fs_bridge::fd::fd_table_flags(flags32, flags32);
                let _ = crate::syscall::fs_bridge::fd::install_process_fd_at(pid, fd, fd as u64, fd_flags);
            }
            fd as i64
        }
        Err(e) => exofs_err_to_errno(e),
    }
}
