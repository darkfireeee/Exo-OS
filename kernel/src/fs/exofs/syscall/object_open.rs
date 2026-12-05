//! object_open.rs — SYS_EXOFS_OBJECT_OPEN (501) — ExoFS object opening.
//!
//! RULE 9 : mandatory copy_from_user().
//! RULE 10: path buffer on the heap.
//! RECUR-01: while, no for.
//! OOM-02  : try_reserve before push.

use super::object_fd::{open_flags, OBJECT_LIFECYCLE_LOCK, OBJECT_TABLE};
use super::object_store;
use super::validation::{exofs_err_to_errno, read_user_path_heap, validate_open_flags, EFAULT};
use crate::fs::exofs::cache::blob_cache::BLOB_CACHE;
use crate::fs::exofs::core::types::{object_id_from_blob_id, BlobId};
use crate::fs::exofs::core::{ExofsError, ExofsResult};
use crate::fs::exofs::path::path_component::validate_component;
use crate::fs::exofs::path::path_index::PathIndex;
use alloc::vec::Vec;

// ─────────────────────────────────────────────────────────────────────────────
// Userspace arguments
// ─────────────────────────────────────────────────────────────────────────────

/// Optional extended arguments passed via `args_ptr`.
///
/// If `args_ptr == 0`, default values apply.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct OpenArgs {
    /// Open flags (O_RDONLY, O_RDWR, O_CREAT, ...).
    pub flags: u32,
    /// POSIX creation permissions (if O_CREAT is active).
    pub mode: u32,
    /// Explicit epoch to open (0 = current epoch).
    pub epoch_id: u64,
    /// Caller's owner UID.
    pub owner_uid: u64,
    /// Expected size (hint to the kernel, 0 = unknown).
    pub size_hint: u64,
    /// Reserved for future extensions.
    pub _reserved: [u64; 2],
}

const _: () = assert!(core::mem::size_of::<OpenArgs>() == 48);

impl OpenArgs {
    fn defaults() -> Self {
        Self {
            flags: open_flags::O_RDONLY,
            mode: 0o644,
            epoch_id: 0,
            owner_uid: 0,
            size_hint: 0,
            _reserved: [0u64; 2],
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Open logic
// ─────────────────────────────────────────────────────────────────────────────

/// Opens an ExoFS object identified by its path.
///
/// Returns the fd (u32) or an ExofsError.
pub(crate) fn open_object(path_bytes: &[u8], path_len: usize, args: &OpenArgs) -> ExofsResult<u32> {
    let _lifecycle = OBJECT_LIFECYCLE_LOCK.lock();
    // Validate flags.
    if args.flags & !0x07FF != 0 {
        return Err(ExofsError::InvalidArgument);
    }
    validate_flags_combination(args.flags)?;

    let resolve_flags = if args.flags & open_flags::O_CREAT != 0 {
        super::path_resolve::resolve_flags::CREATE_IF_ABSENT
    } else {
        0
    };
    let resolved =
        super::path_resolve::resolve_path_to_blob(&path_bytes[..path_len], resolve_flags)?;
    let blob_id = crate::fs::exofs::core::types::BlobId(resolved.blob_id);

    ensure_parent_directory_index(path_bytes, path_len, blob_id)?;

    let persisted_size = if args.size_hint != 0 {
        args.size_hint
    } else {
        BLOB_CACHE
            .len(&blob_id)
            .map(|len| len as u64)
            .or_else(|| object_store::persisted_size(&blob_id))
            .unwrap_or(0)
    };

    // Open via the fd table.
    let fd = OBJECT_TABLE.open(
        blob_id,
        args.flags,
        persisted_size,
        args.epoch_id,
        args.owner_uid,
    )?;

    if args.flags & open_flags::O_TRUNC != 0 {
        if let Err(err) = super::object_write::truncate_blob(blob_id, 0) {
            OBJECT_TABLE.close(fd);
            return Err(err);
        }
        OBJECT_TABLE.set_size(fd, 0)?;
    }

    Ok(fd)
}

fn object_id_from_blob(blob_id: &BlobId) -> crate::fs::exofs::core::ObjectId {
    object_id_from_blob_id(blob_id)
}

fn ensure_parent_directory_index(
    path_bytes: &[u8],
    path_len: usize,
    blob_id: BlobId,
) -> ExofsResult<()> {
    if path_len == 0 {
        return Ok(());
    }

    let path = &path_bytes[..path_len];
    let mut slash = None;
    let mut i = path.len();
    while i > 0 {
        i -= 1;
        if path[i] == b'/' {
            slash = Some(i);
            break;
        }
    }

    let slash = match slash {
        Some(s) if s > 0 => s,
        _ => return Ok(()),
    };

    let parent_path = &path[..slash];
    let name = &path[slash + 1..path_len];
    if name.is_empty() {
        return Ok(());
    }

    let parent_blob = BlobId::from_bytes_blake3(parent_path);
    let parent_oid = object_id_from_blob(&parent_blob);

    let mut index =
        if let Some(bytes) = crate::fs::exofs::cache::blob_cache::BLOB_CACHE.get(&parent_blob) {
            PathIndex::from_bytes(&bytes).unwrap_or_else(|_| PathIndex::new(parent_oid))
        } else {
            PathIndex::new(parent_oid)
        };

    let comp = validate_component(name).map_err(|_| ExofsError::InvalidPathComponent)?;
    let child_oid = object_id_from_blob(&blob_id);
    let _ = index.insert(&comp, child_oid, 0);
    let bytes = index.serialize()?;
    crate::fs::exofs::cache::blob_cache::BLOB_CACHE.insert(parent_blob, bytes)?;
    crate::fs::exofs::cache::blob_cache::BLOB_CACHE
        .mark_dirty(&parent_blob)
        .ok();
    Ok(())
}

/// Reads OpenArgs from userspace (or returns default values if
/// `args_ptr == 0`).
fn read_open_args(args_ptr: u64, flags_fallback: u32) -> Result<OpenArgs, i64> {
    if args_ptr == 0 {
        let mut a = OpenArgs::defaults();
        a.flags = flags_fallback;
        return Ok(a);
    }
    // RULE 9: copy_from_user for userspace struct.
    let _a = OpenArgs::defaults();
    // SAFETY: security invariant verified by the calling function's preconditions.
    unsafe { super::validation::copy_struct_from_user::<OpenArgs>(args_ptr).map_err(|_| EFAULT) }
}

// ─────────────────────────────────────────────────────────────────────────────
// Handler syscall SYS_EXOFS_OBJECT_OPEN (501)
// ─────────────────────────────────────────────────────────────────────────────

/// `exofs_object_open(path_ptr, path_len, flags, out_fd_ptr, args_ptr, _) -> fd or errno`
///
/// - `path_ptr`   : userspace pointer to NUL-terminated path (UTF-8).
/// - `path_len`   : maximum path length (hint <= PATH_MAX).
/// - `flags`      : O_RDONLY/O_WRONLY/O_RDWR/O_CREAT/O_TRUNC/O_EXCL.
/// - `out_fd_ptr` : optional pointer to userspace u32 to store the fd.
/// - `args_ptr`   : optional pointer to `OpenArgs` (0 = default values).
/// - Returns    : fd (>= 4) on success, negative errno otherwise.
pub fn sys_exofs_object_open(
    path_ptr: u64,
    _path_len: u64,
    flags: u64,
    out_fd_ptr: u64,
    args_ptr: u64,
    cap_rights: u64,
) -> i64 {
    // 1. Basic validation.
    if path_ptr == 0 {
        return EFAULT;
    }

    // 2. Read the path (heap, RULE 10).
    let mut path_buf: Vec<u8> = Vec::new();
    let actual_len = match read_user_path_heap(path_ptr, &mut path_buf) {
        Ok(l) => l,
        Err(e) => return e,
    };

    // 3. Read OpenArgs.
    let open_args = match read_open_args(args_ptr, flags as u32) {
        Ok(a) => a,
        Err(e) => return e,
    };

    // 4. Validate flags.
    if let Err(e) = validate_open_flags(open_args.flags as u64) {
        return e;
    }

    // Zero-Trust MLS: per-process access policy check (POLICY-007).
    if let Err(errno) = super::validation::check_exofs_zt_access(
        open_flags::can_read(open_args.flags),
        open_flags::can_write(open_args.flags),
    ) {
        return errno;
    }

    // FIX-SEC-T0.3: the `cap_rights` arg (self-declared bitmask) is no longer proof
    // of authority — ignore it. Real authority = the capability MINTED below,
    // stored in the process's cap_table and checked on every subsequent operation.
    let _ = cap_rights;

    // 5. Open the object.
    let fd = match open_object(&path_buf, actual_len, &open_args) {
        Ok(fd) => fd,
        Err(e) => return exofs_err_to_errno(e),
    };

    // FIX-SEC-T0.3: mint a REAL capability on the opened object, rights derived
    // from flags (RDONLY->READ|STAT|LIST; RDWR->+WRITE|CREATE|DELETE|SETMETA). The process
    // will hold this cap; object_read/write/stat/... will check it via check_object_cap.
    if let Ok(bid) = OBJECT_TABLE.blob_id_of(fd) {
        let oid = super::captable::object_id_of_blob(&bid);
        if let Err(e) = super::captable::grant_object_cap(
            oid,
            super::captable::rights_from_open_flags(open_args.flags),
        ) {
            OBJECT_TABLE.close(fd);
            return e;
        }
    }

    // 6. Write the fd to userspace if requested.
    if out_fd_ptr != 0 {
        if let Err(e) = super::validation::write_user_buf(out_fd_ptr, &fd.to_le_bytes()) {
            // Close the fd before returning the error.
            OBJECT_TABLE.close(fd);
            return e;
        }
    }

    let pid = crate::syscall::fast_path::syscall_current_pid();
    if pid != 0 {
        let fd_flags = crate::syscall::fs_bridge::fd::fd_table_flags(open_args.flags, open_args.flags);
        let _ = crate::syscall::fs_bridge::fd::install_process_fd_at(pid, fd, fd as u64, fd_flags);
    }

    fd as i64
}

// ─────────────────────────────────────────────────────────────────────────────
// Flag constants (re-exported for user syscalls)
// ─────────────────────────────────────────────────────────────────────────────

pub use super::object_fd::open_flags as flags;

// ─────────────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
use crate::fs::exofs::test_support::TestUnwrapExt;
#[cfg(test)]
mod tests {
    use super::*;

    fn make_path(s: &str) -> Vec<u8> {
        let b = s.as_bytes();
        let mut v = Vec::new();
        v.try_reserve(b.len().saturating_add(1)).test_unwrap();
        let mut i = 0usize;
        while i < b.len() {
            v.push(b[i]);
            i = i.wrapping_add(1);
        }
        v.push(0u8); // NUL
        v
    }

    #[test]
    fn test_open_rdonly_default_args() {
        let args = OpenArgs {
            flags: open_flags::O_RDONLY,
            ..OpenArgs::defaults()
        };
        let path = make_path("/test/file1");
        let fd = open_object(&path, path.len() - 1, &args).test_unwrap();
        assert!(fd >= super::super::object_fd::FD_RESERVED);
        OBJECT_TABLE.close(fd);
    }

    #[test]
    fn test_open_rdwr() {
        let args = OpenArgs {
            flags: open_flags::O_RDWR,
            ..OpenArgs::defaults()
        };
        let path = make_path("/test/rw");
        let fd = open_object(&path, path.len() - 1, &args).test_unwrap();
        assert!(OBJECT_TABLE.check_readable(fd).is_ok());
        assert!(OBJECT_TABLE.check_writable(fd).is_ok());
        OBJECT_TABLE.close(fd);
    }

    #[test]
    fn test_open_wronly() {
        let args = OpenArgs {
            flags: open_flags::O_WRONLY,
            ..OpenArgs::defaults()
        };
        let path = make_path("/w/only");
        let fd = open_object(&path, path.len() - 1, &args).test_unwrap();
        assert!(OBJECT_TABLE.check_readable(fd).is_err());
        assert!(OBJECT_TABLE.check_writable(fd).is_ok());
        OBJECT_TABLE.close(fd);
    }

    #[test]
    fn test_open_bad_flags_rejected() {
        let args = OpenArgs {
            flags: 0xDEAD_BEEF,
            ..OpenArgs::defaults()
        };
        let path = make_path("/bad");
        assert!(open_object(&path, path.len() - 1, &args).is_err());
    }

    #[test]
    fn test_open_two_different_paths_different_fds() {
        let args = OpenArgs::defaults();
        let p1 = make_path("/file/alpha");
        let p2 = make_path("/file/beta");
        let fd1 = open_object(&p1, p1.len() - 1, &args).test_unwrap();
        let fd2 = open_object(&p2, p2.len() - 1, &args).test_unwrap();
        assert_ne!(fd1, fd2);
        OBJECT_TABLE.close(fd1);
        OBJECT_TABLE.close(fd2);
    }

    #[test]
    fn test_open_blob_id_derived_from_path() {
        let args = OpenArgs::defaults();
        let p1 = make_path("/unique/path/a");
        let p2 = make_path("/unique/path/a");
        let fd1 = open_object(&p1, p1.len() - 1, &args).test_unwrap();
        let fd2 = open_object(&p2, p2.len() - 1, &args).test_unwrap();
        let b1 = OBJECT_TABLE.blob_id_of(fd1).test_unwrap();
        let b2 = OBJECT_TABLE.blob_id_of(fd2).test_unwrap();
        assert_eq!(b1.0, b2.0);
        OBJECT_TABLE.close(fd1);
        OBJECT_TABLE.close(fd2);
    }

    #[test]
    fn test_sys_open_null_path() {
        assert_eq!(sys_exofs_object_open(0, 0, 0, 0, 0, 0), EFAULT);
    }

    #[test]
    fn test_open_with_size_hint() {
        let args = OpenArgs {
            flags: open_flags::O_RDONLY,
            size_hint: 4096,
            ..OpenArgs::defaults()
        };
        let path = make_path("/sized/blob");
        let fd = open_object(&path, path.len() - 1, &args).test_unwrap();
        let entry = OBJECT_TABLE.get(fd).test_unwrap();
        assert_eq!(entry.size, 4096);
        OBJECT_TABLE.close(fd);
    }

    #[test]
    fn test_open_with_epoch_id() {
        let args = OpenArgs {
            flags: open_flags::O_RDONLY,
            epoch_id: 42,
            ..OpenArgs::defaults()
        };
        let path = make_path("/epoch/42");
        let fd = open_object(&path, path.len() - 1, &args).test_unwrap();
        let entry = OBJECT_TABLE.get(fd).test_unwrap();
        assert_eq!(entry.epoch_id, 42);
        OBJECT_TABLE.close(fd);
    }

    #[test]
    fn test_open_args_defaults() {
        let a = OpenArgs::defaults();
        assert_eq!(a.flags, open_flags::O_RDONLY);
        assert_eq!(a.epoch_id, 0);
    }

    #[test]
    fn test_open_args_size() {
        assert_eq!(core::mem::size_of::<OpenArgs>(), 48);
    }

    #[test]
    fn test_read_open_args_fallback() {
        let a = read_open_args(0, open_flags::O_WRONLY).test_unwrap();
        assert_eq!(a.flags, open_flags::O_WRONLY);
    }

    #[test]
    fn test_open_close_count_restored() {
        let before = OBJECT_TABLE.open_count();
        let args = OpenArgs::defaults();
        let path = make_path("/cnt/test");
        let fd = open_object(&path, path.len() - 1, &args).test_unwrap();
        assert_eq!(OBJECT_TABLE.open_count(), before + 1);
        OBJECT_TABLE.close(fd);
        assert_eq!(OBJECT_TABLE.open_count(), before);
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Additional open helpers
// ─────────────────────────────────────────────────────────────────────────────

/// Detailed result of an open operation, optionally returned to userspace.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct OpenResult {
    /// Assigned fd number.
    pub fd: u32,
    /// Padding.
    pub _pad: u32,
    /// Object BlobId (32 bytes).
    pub blob_id: [u8; 32],
    /// Current size of the object in bytes.
    pub size: u64,
    /// Epoch at open time.
    pub epoch_id: u64,
    /// Effectively applied flags.
    pub flags: u32,
    /// Padding.
    pub _pad2: u32,
    /// Reserved for future ABI extensions.
    pub _reserved: [u8; 8],
}

const _: () = assert!(
    core::mem::size_of::<OpenResult>() == 72,
    "OpenResult ABI size changed — verifier syscall object_open"
);

/// Opens an fd and populates an `OpenResult`.
pub fn open_object_full(
    path_bytes: &[u8],
    path_len: usize,
    args: &OpenArgs,
) -> ExofsResult<OpenResult> {
    let fd = open_object(path_bytes, path_len, args)?;
    let entry = OBJECT_TABLE.get(fd)?;
    Ok(OpenResult {
        fd,
        _pad: 0,
        blob_id: entry.blob_id.0,
        size: entry.size,
        epoch_id: entry.epoch_id,
        flags: entry.flags,
        _pad2: 0,
        _reserved: [0u8; 8],
    })
}

/// Checks compatibility of flags with a specific access mode.
///
/// `access`: 0 = read, 1 = write, 2 = both.
pub fn check_access_flags(flags: u32, access: u8) -> ExofsResult<()> {
    match access {
        0 => {
            if !open_flags::can_read(flags) {
                Err(ExofsError::PermissionDenied)
            } else {
                Ok(())
            }
        }
        1 => {
            if !open_flags::can_write(flags) {
                Err(ExofsError::PermissionDenied)
            } else {
                Ok(())
            }
        }
        2 => {
            if !open_flags::can_read(flags) || !open_flags::can_write(flags) {
                Err(ExofsError::PermissionDenied)
            } else {
                Ok(())
            }
        }
        _ => Err(ExofsError::InvalidArgument),
    }
}

/// Validates a flag combination for consistency.
///
/// E.g.: O_RDONLY + O_TRUNC is invalid (cannot truncate when reading).
pub fn validate_flags_combination(flags: u32) -> ExofsResult<()> {
    let rw = flags & 0x0003;
    if rw == open_flags::O_RDONLY && (flags & open_flags::O_TRUNC != 0) {
        return Err(ExofsError::InvalidArgument);
    }
    if rw == open_flags::O_RDONLY && (flags & open_flags::O_APPEND != 0) {
        return Err(ExofsError::InvalidArgument);
    }
    Ok(())
}

#[cfg(test)]
mod tests_extended {
    use super::*;

    #[test]
    fn test_open_result_size() {
        assert_eq!(core::mem::size_of::<OpenResult>(), 72);
    }

    #[test]
    fn test_open_object_full_ok() {
        let args = OpenArgs {
            flags: open_flags::O_RDWR,
            size_hint: 512,
            ..OpenArgs::defaults()
        };
        let path = b"/full/result";
        let r = open_object_full(path, path.len(), &args).test_unwrap();
        assert!(r.fd >= super::super::object_fd::FD_RESERVED);
        assert_eq!(r.size, 512);
        assert_eq!(r.flags, open_flags::O_RDWR);
        OBJECT_TABLE.close(r.fd);
    }

    #[test]
    fn test_check_access_read() {
        assert!(check_access_flags(open_flags::O_RDONLY, 0).is_ok());
        assert!(check_access_flags(open_flags::O_RDWR, 0).is_ok());
        assert!(check_access_flags(open_flags::O_WRONLY, 0).is_err());
    }

    #[test]
    fn test_check_access_write() {
        assert!(check_access_flags(open_flags::O_WRONLY, 1).is_ok());
        assert!(check_access_flags(open_flags::O_RDWR, 1).is_ok());
        assert!(check_access_flags(open_flags::O_RDONLY, 1).is_err());
    }

    #[test]
    fn test_check_access_rw() {
        assert!(check_access_flags(open_flags::O_RDWR, 2).is_ok());
        assert!(check_access_flags(open_flags::O_RDONLY, 2).is_err());
        assert!(check_access_flags(open_flags::O_WRONLY, 2).is_err());
    }

    #[test]
    fn test_validate_flags_combo_rdonly_trunc() {
        let f = open_flags::O_RDONLY | open_flags::O_TRUNC;
        assert!(validate_flags_combination(f).is_err());
    }

    #[test]
    fn test_validate_flags_combo_rdonly_append() {
        let f = open_flags::O_RDONLY | open_flags::O_APPEND;
        assert!(validate_flags_combination(f).is_err());
    }

    #[test]
    fn test_validate_flags_combo_rdwr_trunc_ok() {
        let f = open_flags::O_RDWR | open_flags::O_TRUNC;
        assert!(validate_flags_combination(f).is_ok());
    }

    #[test]
    fn test_open_object_full_bad_flags() {
        let args = OpenArgs {
            flags: 0xDEAD_CAFE,
            ..OpenArgs::defaults()
        };
        let path = b"/bad/flags";
        assert!(open_object_full(path, path.len(), &args).is_err());
    }
}
