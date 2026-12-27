//! # syscall/table/fs/exofs_wrappers.rs — The native calls of ExoFS
//!
//! There is one door to files. What is left of the native calls goes through the functions of the POSIX calls: same
//! rights, same file tokens, same links, volumes and devices. They only answer in their own form.

use crate::fs::exofs::core::types::{object_id_from_blob_id, BlobId};
use crate::fs::exofs::syscall::validation::exofs_err_to_errno;
use crate::syscall::fs_bridge::{self, FsBridgeError, LinuxStat, S_IFDIR, S_IFMT};
use crate::syscall::numbers::*;
use crate::syscall::table::common::*;
use crate::syscall::validation::{read_user_path, write_user_typed};

/// `stat` and `lstat` of the flags of 500 and 506.
const NO_FOLLOW: u64 = 0x0002;
/// 506: the first argument is a descriptor.
const USE_FD: u64 = 0x0001;
/// Length of [`FileStat`], which is also how the three-argument form of 506 is told.
const FILE_STAT_LEN: u64 = 104;

/// Answer of 500, as `ExofsPathResolveResult` of `exo-abi` reads it.
#[repr(C)]
#[derive(Clone, Copy)]
struct PathResolved {
    blob_id: [u8; 32],
    object_id: [u8; 32],
    /// 1: a folder.
    object_kind: u8,
    _pad: [u8; 7],
    size_bytes: u64,
    epoch_id: u64,
    link_count: u32,
    flags: u32,
    _reserved: [u8; 8],
}
const _: () = assert!(core::mem::size_of::<PathResolved>() == 104);

/// Answer of 506, as `ExoFsFileStat` of `exo-syscall` and of `std` reads it.
#[repr(C)]
#[derive(Clone, Copy)]
struct FileStat {
    object_id: [u8; 32],
    content_hash: [u8; 32],
    size: u64,
    mode: u32,
    flags: u32,
    ctime_ns: u64,
    mtime_ns: u64,
    generation: u64,
}
const _: () = assert!(core::mem::size_of::<FileStat>() == FILE_STAT_LEN as usize);

fn is_folder(stat: &LinuxStat) -> bool {
    stat.st_mode & S_IFMT == S_IFDIR
}

fn found(of: Result<(LinuxStat, BlobId), FsBridgeError>) -> Result<(LinuxStat, BlobId), i64> {
    of.map_err(|error| error.to_errno())
}

/// 500: the identifier, the kind and the size of what a path leads to.
pub fn sys_exofs_path_resolve(path_ptr: u64, _path_len: u64, flags: u64, out_ptr: u64, _a5: u64, _a6: u64) -> i64 {
    stat_inc(SYS_EXOFS_PATH_RESOLVE);
    if flags & !NO_FOLLOW != 0 {
        return EINVAL;
    }
    let path = match read_user_path(path_ptr) {
        Ok(path) => path,
        Err(error) => return error.to_errno(),
    };
    let (stat, blob) = match found(fs_bridge::stat_of_path(path.as_bytes(), flags & NO_FOLLOW == 0)) {
        Ok(found) => found,
        Err(errno) => return errno,
    };
    let answer = PathResolved {
        blob_id: blob.0,
        object_id: object_id_from_blob_id(&blob).0,
        object_kind: u8::from(is_folder(&stat)),
        _pad: [0; 7],
        size_bytes: stat.st_size as u64,
        epoch_id: 0,
        link_count: stat.st_nlink as u32,
        flags: 0,
        _reserved: [0; 8],
    };
    write_user_typed(out_ptr, answer).map_or(EFAULT, |()| 0)
}

fn nanoseconds(time: fs_bridge::LinuxTimespec) -> u64 {
    (time.tv_sec as u64).saturating_mul(1_000_000_000).saturating_add(time.tv_nsec as u64)
}

/// 506: `stat` in the form of ExoFS. `(fd, answer, 104)`, or `(path or fd, length, flags, answer)`.
pub fn sys_exofs_object_stat(target: u64, length: u64, flags: u64, out_ptr: u64, _a5: u64, _a6: u64) -> i64 {
    stat_inc(SYS_EXOFS_OBJECT_STAT);
    let (out_ptr, flags) = if out_ptr == 0 && flags == FILE_STAT_LEN { (length, USE_FD) } else { (out_ptr, flags) };
    if flags & !(USE_FD | NO_FOLLOW) != 0 {
        return EINVAL;
    }
    let of = if flags & USE_FD != 0 {
        match u32::try_from(target) {
            Ok(fd) => fs_bridge::stat_of_fd(fd, current_pid_u32()),
            Err(_) => return EBADF,
        }
    } else {
        match read_user_path(target) {
            Ok(path) => fs_bridge::stat_of_path(path.as_bytes(), flags & NO_FOLLOW == 0),
            Err(error) => return error.to_errno(),
        }
    };
    let (stat, blob) = match found(of) {
        Ok(found) => found,
        Err(errno) => return errno,
    };
    let answer = FileStat {
        object_id: object_id_from_blob_id(&blob).0,
        content_hash: blob.0,
        size: stat.st_size as u64,
        mode: stat.st_mode,
        flags: 0,
        ctime_ns: nanoseconds(stat.st_ctim),
        mtime_ns: nanoseconds(stat.st_mtim),
        generation: 0,
    };
    write_user_typed(out_ptr, answer).map_or(EFAULT, |()| 0)
}

/// 519: `open`, under its former number.
pub fn sys_exofs_open_by_path(path_ptr: u64, flags: u64, mode: u64, _a4: u64, _a5: u64, _a6: u64) -> i64 {
    super::descriptors::sys_open(path_ptr, flags, mode, 0, 0, 0)
}

/// Checks the disk (`fs/exofs/recovery/check.rs`), and repairs it with `DISK_CHECK_REPAIR`: only with a token for the disk.
/// Writes what it finds as lines of text. Returns their length, plus `DISK_CHECK_MORE` if it has to
/// be called again.
pub fn sys_disk_check(flags: u64, buffer: u64, length: u64, _a4: u64, _a5: u64, _a6: u64) -> i64 {
    use crate::fs::exofs::recovery::check;
    stat_inc(SYS_DISK_CHECK);
    use crate::security::capability::places::{holds, Place};
    if !fs_bridge::caller_has_root_creds(current_pid_u32()) && !holds(current_pid_u32(), Place::Disk) {
        return EPERM;
    }
    let start = match flags {
        0 => None,
        DISK_CHECK_START => Some(false),
        flags if flags == DISK_CHECK_START | DISK_CHECK_REPAIR => Some(true),
        _ => return EINVAL,
    };
    if length == 0 || length > u32::MAX as u64 {
        return EINVAL;
    }
    let (text, is_done) = match check::next_text(start, length as usize) {
        Ok(next) => next,
        Err(error) => return exofs_err_to_errno(error),
    };
    if crate::syscall::validation::copy_to_user(buffer as *mut u8, text.as_ptr(), text.len()).is_err() {
        return EFAULT;
    }
    text.len() as i64 | if is_done { 0 } else { DISK_CHECK_MORE as i64 }
}

#[cfg(test)]
mod tests {
    #[test]
    fn nobody_traces_another_program() {
        use crate::syscall::numbers::{EPERM, SYS_PTRACE};
        assert_eq!(crate::syscall::table::get_handler(SYS_PTRACE)(0, 1, 0, 0, 0, 0), EPERM);
    }

    #[test]
    fn the_native_calls_of_exofs_that_are_gone_answer_enosys() {
        for nr in (501..=505).chain(507..=518).chain([520]) {
            assert_eq!(crate::syscall::table::get_handler(nr)(0, 0, 0, 0, 0, 0), crate::syscall::numbers::ENOSYS, "{nr}");
        }
    }
}
