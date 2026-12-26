//! # syscall/table/fs/exofs_wrappers.rs — Wrappers for native ExoFS calls

use crate::syscall::fs_bridge;
use crate::syscall::numbers::*;
use crate::syscall::table::common::*;
use crate::fs::exofs::syscall::validation::exofs_err_to_errno;

pub use crate::fs::exofs::syscall::{
    sys_exofs_epoch_commit, sys_exofs_gc_trigger, sys_exofs_get_content_hash,
    sys_exofs_object_create,
    sys_exofs_object_delete, sys_exofs_object_open, sys_exofs_object_read,
    sys_exofs_object_set_meta, sys_exofs_object_stat, sys_exofs_object_write,
    sys_exofs_open_by_path, sys_exofs_path_resolve, sys_exofs_readdir,
    sys_exofs_relation_create, sys_exofs_relation_query, sys_exofs_snapshot_create,
    sys_exofs_snapshot_mount,
};

/// ABI wrapper for SYS_EXOFS_OBJECT_SET_META.
///
/// New contract: a1=args_ptr(SetMetaArgs), a2=cap_token, a3..a6 ignored.
pub fn sys_exofs_object_set_meta_abi(
    args_ptr: u64,
    cap_token: u64,
    _a3: u64,
    _a4: u64,
    _a5: u64,
    _a6: u64,
) -> i64 {
    sys_exofs_object_set_meta(args_ptr, cap_token)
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
