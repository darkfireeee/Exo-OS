//! # syscall/fs_bridge/path_ops/operations.rs — POSIX / VFS operations on files and directories

use super::super::*;
use super::resolution::*;
use alloc::vec::Vec;

use crate::fs::exofs::cache::BLOB_CACHE;
use crate::fs::exofs::core::{BlobId, ExofsError};
use crate::fs::exofs::syscall::blob_names;
use crate::fs::exofs::syscall::object_fd::{open_flags, OBJECT_TABLE};
use crate::security::capability::files;
use crate::syscall::validation::write_user_typed;

/// FIX-10: Returns `true` for kernel/system-owned directory hierarchies that
/// non-root processes (`euid != 0`) MUST NOT mutate (write/create/unlink/rename/mkdir).
#[inline]
pub fn is_protected_system_path(path: &[u8]) -> bool {
    path == b"/"
        || path == b"/etc"
        || path.starts_with(b"/etc/")
        || path == b"/sbin"
        || path.starts_with(b"/sbin/")
        || path == b"/bin"
        || path.starts_with(b"/bin/")
        || path == b"/lib"
        || path.starts_with(b"/lib/")
        || path == b"/usr"
        || path.starts_with(b"/usr/")
        || path == b"/boot"
        || path.starts_with(b"/boot/")
        || path == b"/sys"
        || path.starts_with(b"/sys/")
        || path == b"/proc"
        || path.starts_with(b"/proc/")
}

/// Whether the checks let `pid` through: the kernel (`pid == 0`) and `init`, see `ProcessControlBlock::is_root`.
/// In host unit tests without a registered PCB for a synthetic PID, defaults to root
/// so standalone `fs_bridge` tests remain unaffected, while any registered non-root PCB
/// (`euid != 0`) is strictly enforced.
#[inline]
pub fn caller_has_root_creds(pid: u32) -> bool {
    if pid <= 1 {
        return true;
    }
    match crate::process::core::registry::PROCESS_REGISTRY
        .find_by_pid(crate::process::core::pid::Pid(pid))
    {
        Some(pcb) => pcb.is_root(),
        None => cfg!(test),
    }
}

/// FIX-10: Enforces Zero-Trust `FS_READONLY`/`NO_FS`/`SANDBOX_FULL` + UID/protected-path
/// write authorization before any filesystem mutation.
fn check_fs_mutation_access_with_root(
    normalized_path: &[u8],
    pid: u32,
    is_root: bool,
) -> Result<(), FsBridgeError> {
    if pid > 1 {
        let restrictions = crate::security::zero_trust::process_restrictions(pid);
        let deny_bits = crate::security::zero_trust::restriction_flags::FS_READONLY
            | crate::security::zero_trust::restriction_flags::NO_FS
            | crate::security::zero_trust::restriction_flags::SANDBOX_FULL;
        if (restrictions & deny_bits) != 0 {
            return Err(FsBridgeError::PermDenied);
        }
    }
    if !is_root && is_protected_system_path(normalized_path) && !crate::security::capability::places::may_change(pid, normalized_path) {
        use crate::security::shield_feed::{file_refusal, file_refused, severity};
        // Anybody can be wrong about their rights. Not a program that has given some up.
        let is_confined = crate::security::zero_trust::process_restrictions(pid) != 0;
        file_refused(pid, file_refusal::SYSTEM, if is_confined { severity::HIGH } else { severity::MEDIUM });
        return Err(FsBridgeError::PermDenied);
    }
    Ok(())
}

pub(crate) fn check_fs_mutation_access(normalized_path: &[u8], pid: u32) -> Result<(), FsBridgeError> {
    check_fs_mutation_access_with_root(normalized_path, pid, caller_has_root_creds(pid))
}

/// `open(path, flags, mode)` → fd.
#[inline]
pub fn fs_open(path: &[u8], flags: u32, mode: u32, pid: u32) -> Result<i64, FsBridgeError> {
    if is_tty_path(path) {
        let fd_flags = fd_table_flags(flags, open_flags::O_RDWR);
        if let Some(logical_fd) = install_process_fd(pid, TTY_PTS0_HANDLE as u64, fd_flags) {
            return Ok(logical_fd as i64);
        }
        return Ok(TTY_PTS0_HANDLE as i64);
    }
    if let Some(result) = open_device(path, flags, pid) {
        return result;
    }
    if !is_fs_ready() {
        return Err(FsBridgeError::NotReady);
    }
    if let Some(place) = removable::find(path, flags & open_flags::O_NOFOLLOW == 0) {
        return removable::open(place, flags, pid);
    }
    let fd_flags = flags & !O_CLOEXEC;
    if !open_flags::validate(fd_flags) {
        return Err(FsBridgeError::Invalid);
    }

    ensure_root_directory()?;
    // Until the file is registered as open, no other program changes a name: the file
    // found here cannot be removed, nor its name be given to another one.
    let names = blob_names::lock_names();
    // FIX-10: Honor POSIX O_NOFOLLOW — do not dereference terminal symlink, return -ELOOP.
    let nofollow = (fd_flags & open_flags::O_NOFOLLOW) != 0;
    let normalized_path =
        resolve_path_with_symlinks(path, !nofollow, fd_flags & open_flags::O_CREAT != 0)?;
    let existing_entry = path_entry(&normalized_path).ok();
    if nofollow
        && existing_entry
            .map(|(_, kind)| kind == PATH_INDEX_KIND_SYMLINK)
            .unwrap_or(false)
    {
        return Err(FsBridgeError::Loop);
    }
    let mut blob_id = match existing_entry {
        Some((existing_blob_id, _)) => existing_blob_id,
        None => allocate_fresh_file_blob(&normalized_path)?,
    };
    let exists = existing_entry.is_some();
    let is_dir = existing_entry
        .map(|(_, kind)| kind == PATH_INDEX_KIND_DIR)
        .unwrap_or(false);

    const O_DIRECTORY: u32 = 0x0001_0000;
    if (flags & O_DIRECTORY != 0) && exists && !is_dir {
        return Err(FsBridgeError::NotDir);
    }
    if is_dir && (open_flags::can_write(fd_flags) || fd_flags & open_flags::O_TRUNC != 0) {
        return Err(FsBridgeError::IsDir);
    }

    let wants_write = open_flags::can_write(fd_flags)
        || (fd_flags & (open_flags::O_CREAT | open_flags::O_TRUNC)) != 0;
    if wants_write {
        check_fs_mutation_access(&normalized_path, pid)?;
    }
    let will_write = open_flags::can_write(fd_flags) || (fd_flags & open_flags::O_TRUNC) != 0;
    if exists {
        // A token for this place is enough to write there, or to read the log.
        use crate::security::capability::places::{may_change, may_read};
        let reads_by_right = open_flags::can_read(fd_flags) && !may_read(pid, &normalized_path);
        let writes_by_right = will_write && !may_change(pid, &normalized_path);
        check_open(&blob_id, reads_by_right, writes_by_right, pid)?;
        let is_socket = stored_mode(&blob_id).is_some_and(|mode| mode & S_IFMT == S_IFSOCK);
        let wanted = files::wanted(open_flags::can_read(fd_flags), will_write);
        if !is_socket && !wanted.is_empty() {
            files::check(pid, &normalized_path, Some(&blob_id), wanted)?;
        }
        if stored_mode(&blob_id).is_some_and(|mode| mode & S_IFMT == S_IFSOCK) {
            const ENXIO: i16 = -6;
            return Err(FsBridgeError::Errno(ENXIO));
        }
    }

    if !exists {
        if fd_flags & open_flags::O_CREAT == 0 {
            return Err(FsBridgeError::NotFound);
        }
        check_name_change(&normalized_path, None, pid)?;
    }
    let was = if is_dir {
        None
    } else {
        let file = exists.then_some(&blob_id);
        crate::security::activity::opening(&normalized_path, file, open_flags::can_read(fd_flags), will_write, pid)
    };
    if exists && (fd_flags & open_flags::O_CREAT != 0) && (fd_flags & open_flags::O_EXCL != 0) {
        return Err(FsBridgeError::Exists);
    }
    if !exists {
        let effective_mode = S_IFREG | apply_umask(mode, 0o666, pid);
        let (parent_path, leaf) = split_parent_and_leaf(&normalized_path)?;
        ensure_directory_exists(&parent_path)?;
        BLOB_CACHE
            .insert_dirty(blob_id, Vec::new())
            .map_err(exofs_to_bridge_error)?;
        set_up_new_file(blob_id, effective_mode, pid, &normalized_path);
        name_new_blob(&parent_path, &leaf, blob_id, PATH_INDEX_KIND_FILE)?;
        files::made(pid, &blob_id);
        crate::security::activity::made(&normalized_path, &blob_id, pid);
    }
    let truncate = fd_flags & open_flags::O_TRUNC != 0;
    if exists && !is_dir && open_flags::can_write(fd_flags) {
        blob_id = blob_to_change(&normalized_path, !truncate, pid)?;
    }
    if truncate {
        if !open_flags::can_write(fd_flags) {
            return Err(FsBridgeError::Invalid);
        }
        if existing_entry
            .map(|(_, kind)| kind == PATH_INDEX_KIND_DIR)
            .unwrap_or(false)
        {
            return Err(FsBridgeError::IsDir);
        }
        BLOB_CACHE
            .insert_dirty(blob_id, Vec::new())
            .map_err(exofs_to_bridge_error)?;
        cut_shared_frames(&blob_id, 0);
        note_write(blob_id);
    }

    if existing_entry.map(|(_, kind)| kind == PATH_INDEX_KIND_DIR).unwrap_or(false) {
        crate::syscall::fs_bridge::cwd::register_dir_path(blob_id, &normalized_path);
    } else {
        // S2: Track execution trust and noexec mount origin on regular files.
        let writable = open_flags::can_write(fd_flags) || (fd_flags & open_flags::O_TRUNC) != 0;
        let mut set_bits = 0u8;
        let mut clear_bits = 0u8;
        if is_noexec_mount_path(&normalized_path) {
            set_bits |= BLOB_EXEC_NOEXEC_MOUNT;
            clear_bits |= BLOB_EXEC_TRUSTED_SYSTEM;
        }
        if !exists || writable {
            set_bits |= BLOB_EXEC_WRITTEN_RUNTIME;
            clear_bits |= BLOB_EXEC_TRUSTED_SYSTEM;
        } else if is_trusted_system_exec_path(&normalized_path)
            && (blob_exec_policy_flags(&blob_id) & BLOB_EXEC_WRITTEN_RUNTIME) == 0
        {
            set_bits |= BLOB_EXEC_TRUSTED_SYSTEM;
        }
        if set_bits != 0 || clear_bits != 0 {
            update_blob_exec_policy(blob_id, set_bits, clear_bits);
        }
    }

    let size = blob_len(&blob_id).map_err(exofs_to_bridge_error)? as u64;
    let fd = OBJECT_TABLE
        .open(blob_id, fd_flags, size, 0, pid as u64)
        .map_err(exofs_to_bridge_error)?;
    if let Some(was) = was {
        OBJECT_TABLE.set_was(fd, was.as_number()).map_err(exofs_to_bridge_error)?;
    }
    // The content may take long to read: the other programs do not wait for it.
    drop(names);
    let reads_a_file = exists && !is_dir && open_flags::can_read(fd_flags);
    let checked = if exists && !is_dir && !truncate {
        content_is_there(&blob_id)
    } else {
        ensure_blob_exists(blob_id)
    };
    let checked = checked
        .and_then(|()| if reads_a_file { check_setting(path, &normalized_path, &blob_id) } else { Ok(()) });
    if let Err(err) = checked {
        close_object_handle_with_cleanup(fd);
        return Err(err);
    }
    if fd_flags & open_flags::O_APPEND != 0 {
        OBJECT_TABLE
            .set_cursor(fd, size)
            .map_err(exofs_to_bridge_error)?;
    }
    if let Some(logical_fd) = install_process_fd(pid, fd as u64, fd_table_flags(flags, fd_flags)) {
        Ok(logical_fd as i64)
    } else {
        Ok(fd as i64)
    }
}

/// `stat(path, stat_ptr)`.
#[inline]
pub fn fs_stat(path: &[u8], stat_ptr: u64, _pid: u32) -> Result<i64, FsBridgeError> {
    if !is_fs_ready() {
        return Err(FsBridgeError::NotReady);
    }
    if stat_ptr == 0 {
        return Err(FsBridgeError::Fault);
    }
    if let Some(stat) = stat_device(path) {
        write_user_typed(stat_ptr, stat).map_err(|_| FsBridgeError::Fault)?;
        return Ok(0);
    }
    if let Some(place) = removable::find(path, true) {
        return removable::give_stat(stat_ptr, removable::stat(&place)?);
    }
    let normalized_path = resolve_path_with_symlinks(path, true, false)?;
    let (blob_id, kind) = path_entry(&normalized_path)?;
    let size = blob_len(&blob_id).map_err(exofs_to_bridge_error)? as u64;
    let is_dir = kind == PATH_INDEX_KIND_DIR;
    let stat = linux_stat_for_blob_meta(blob_id, size, kind, is_dir);
    write_user_typed(stat_ptr, stat).map_err(|_| FsBridgeError::Fault)?;
    Ok(0)
}

/// `lstat(path, stat_ptr)` — does not follow the terminal symlink.
#[inline]
pub fn fs_lstat(path: &[u8], stat_ptr: u64, _pid: u32) -> Result<i64, FsBridgeError> {
    if !is_fs_ready() {
        return Err(FsBridgeError::NotReady);
    }
    if stat_ptr == 0 {
        return Err(FsBridgeError::Fault);
    }
    if let Some(stat) = stat_device(path) {
        write_user_typed(stat_ptr, stat).map_err(|_| FsBridgeError::Fault)?;
        return Ok(0);
    }
    if let Some(place) = removable::find(path, false) {
        return removable::give_stat(stat_ptr, removable::stat(&place)?);
    }
    let normalized_path = resolve_path_with_symlinks(path, false, false)?;
    let (blob_id, kind) = path_entry(&normalized_path)?;
    let stat = linux_stat_for_blob_meta(
        blob_id,
        blob_len(&blob_id).map_err(exofs_to_bridge_error)? as u64,
        kind,
        kind == PATH_INDEX_KIND_DIR,
    );
    write_user_typed(stat_ptr, stat).map_err(|_| FsBridgeError::Fault)?;
    Ok(0)
}

/// `fstat(fd, stat_ptr)`.
#[inline]
pub fn fs_fstat(fd: u32, stat_ptr: u64, pid: u32) -> Result<i64, FsBridgeError> {
    if !is_fs_ready() {
        return Err(FsBridgeError::NotReady);
    }
    if stat_ptr == 0 {
        return Err(FsBridgeError::Fault);
    }
    let obj_fd = resolve_fd(pid, fd)?.handle;
    let entry = OBJECT_TABLE.get(obj_fd).map_err(exofs_to_bridge_error)?;
    if let Some(stat) = device_stat(entry.blob_id).or_else(|| stream_stat(entry.blob_id)) {
        write_user_typed(stat_ptr, stat).map_err(|_| FsBridgeError::Fault)?;
        return Ok(0);
    }
    if let Some(stat) = removable::stat_opened(&entry.blob_id) {
        return removable::give_stat(stat_ptr, stat?);
    }
    let is_dir = blob_is_directory_by_id(&entry.blob_id);
    let kind = if is_dir {
        PATH_INDEX_KIND_DIR
    } else {
        PATH_INDEX_KIND_FILE
    };
    let stat = linux_stat_for_blob_meta(
        entry.blob_id,
        blob_len(&entry.blob_id).map_err(exofs_to_bridge_error)? as u64,
        kind,
        is_dir,
    );
    write_user_typed(stat_ptr, stat).map_err(|_| FsBridgeError::Fault)?;
    Ok(0)
}

/// The name is there: without its content, this is a damaged disk and not an empty file.
fn content_is_there(blob_id: &BlobId) -> Result<(), FsBridgeError> {
    match crate::fs::exofs::syscall::blob_load::load_into_cache(blob_id) {
        Ok(true) => Ok(()),
        Ok(false) => Err(exofs_to_bridge_error(ExofsError::IoError)),
        Err(error) => Err(exofs_to_bridge_error(error)),
    }
}

/// With a signed system, the settings that say what programs may do are only read if they are the
/// signed ones: at the path that is asked for, and at the one that the links lead to.
pub(crate) fn check_setting(asked: &[u8], found: &[u8], blob_id: &BlobId) -> Result<(), FsBridgeError> {
    // The program that asks is not guilty: the disk was changed while the machine was off.
    use crate::arch::x86_64::terminal::debug_write;
    use crate::security::integrity_check::system_files::may_read;

    let asked = path_buf_to_bytes(&absolute_path(asked)?)?;
    if [&asked[..], found].into_iter().all(|path| may_read(path, || snapshot_blob(blob_id).ok())) {
        return Ok(());
    }
    for text in [b"settings: not the signed content, refused: ", found, b"\n"] {
        debug_write(text);
    }
    Err(FsBridgeError::PermDenied)
}

/// `openat(dirfd, path, flags, mode)`.
#[inline]
pub fn fs_openat(
    dirfd: i32,
    path: &[u8],
    flags: u32,
    mode: u32,
    pid: u32,
) -> Result<i64, FsBridgeError> {
    if !is_fs_ready() {
        return Err(FsBridgeError::NotReady);
    }
    let resolved = resolve_dirfd_path(dirfd, path, pid)?;
    fs_open(&resolved, flags, mode, pid)
}

/// `mkdir(path, mode)`.
#[inline(never)]
pub fn fs_mkdir(path: &[u8], mode: u32, pid: u32) -> Result<i64, FsBridgeError> {
    if !is_fs_ready() {
        return Err(FsBridgeError::NotReady);
    }
    if let Some(place) = removable::find(path, false) {
        return removable::create_directory(&place, pid);
    }
    ensure_root_directory()?;
    // From here to the end, no other program changes a name.
    let _names = blob_names::lock_names();
    let normalized_path = resolve_path_with_symlinks(path, false, true)?;
    if normalized_path == b"/" {
        return Err(FsBridgeError::Exists);
    }
    let (parent_path, leaf) = split_parent_and_leaf(&normalized_path)?;
    ensure_directory_exists(&parent_path)?;
    check_name_change(&normalized_path, None, pid)?;
    if path_entry(&normalized_path).is_ok() {
        return Err(FsBridgeError::Exists);
    }
    let blob_id = allocate_fresh_file_blob(&normalized_path)?;
    let effective_mode = S_IFDIR | apply_umask(mode, 0o777, pid);
    insert_empty_directory(blob_id, &parent_path)?;
    set_up_new_file(blob_id, effective_mode, pid, &normalized_path);
    name_new_blob(&parent_path, &leaf, blob_id, PATH_INDEX_KIND_DIR)?;
    files::made(pid, &blob_id);
    crate::syscall::fs_bridge::cwd::register_dir_path(blob_id, &normalized_path);
    Ok(0)
}

/// `rmdir(path)`.
#[inline]
pub fn fs_rmdir(path: &[u8], pid: u32) -> Result<i64, FsBridgeError> {
    if !is_fs_ready() {
        return Err(FsBridgeError::NotReady);
    }
    if let Some(place) = removable::find(path, false) {
        return removable::remove(&place, true, pid);
    }
    // From here to the end, no other program changes a name.
    let _names = blob_names::lock_names();
    let normalized_path = resolve_path_with_symlinks(path, false, false)?;
    if normalized_path == b"/" {
        return Err(FsBridgeError::PermDenied);
    }
    let (parent_path, leaf) = split_parent_and_leaf(&normalized_path)?;
    let (blob_id, kind) = path_entry(&normalized_path)?;
    check_name_change(&normalized_path, Some(&blob_id), pid)?;
    // Not loaded to find out: a file may be larger than one allocation.
    if kind != PATH_INDEX_KIND_DIR && !blob_is_directory_by_id(&blob_id) {
        return Err(FsBridgeError::NotDir);
    }
    let data = snapshot_blob(&blob_id)?;
    let entry_count = path_index_entry_count(&data).ok_or(FsBridgeError::NotDir)?;
    if entry_count != 0 {
        return Err(FsBridgeError::NotEmpty);
    }
    remove_parent_entry(&parent_path, &leaf)?;
    name_removed(blob_id, PATH_INDEX_KIND_DIR, pid)?;
    Ok(0)
}

/// `unlink(path)`.
#[inline]
pub fn fs_unlink(path: &[u8], pid: u32) -> Result<i64, FsBridgeError> {
    if !is_fs_ready() {
        return Err(FsBridgeError::NotReady);
    }
    if let Some(place) = removable::find(path, false) {
        return removable::remove(&place, false, pid);
    }
    // From here to the end, no other program changes a name.
    let _names = blob_names::lock_names();
    let normalized_path = resolve_path_with_symlinks(path, false, false)?;
    if normalized_path == b"/" {
        return Err(FsBridgeError::PermDenied);
    }
    let (parent_path, leaf) = split_parent_and_leaf(&normalized_path)?;
    let (blob_id, kind) = path_entry(&normalized_path)?;
    check_name_change(&normalized_path, Some(&blob_id), pid)?;
    // The content is not needed: a file whose data is missing can still be removed.
    if kind == PATH_INDEX_KIND_DIR || blob_is_directory_by_id(&blob_id) {
        return Err(FsBridgeError::IsDir);
    }
    crate::security::activity::removing(&normalized_path, &blob_id, pid);
    remove_parent_entry(&parent_path, &leaf)?;
    name_removed(blob_id, kind, pid)?;
    Ok(0)
}

/// `rename(oldpath, newpath)`.
#[inline]
pub fn fs_rename(old_path: &[u8], new_path: &[u8], pid: u32) -> Result<i64, FsBridgeError> {
    if !is_fs_ready() {
        return Err(FsBridgeError::NotReady);
    }
    if let Some(result) = removable::rename(old_path, new_path, pid) {
        return result;
    }
    // From here to the end, no other program changes a name.
    let _names = blob_names::lock_names();
    let old_normalized = resolve_path_with_symlinks(old_path, false, false)?;
    let new_normalized = resolve_path_with_symlinks(new_path, false, true)?;
    if old_normalized == new_normalized {
        return Ok(0);
    }
    if old_normalized == b"/" || new_normalized == b"/" {
        return Err(FsBridgeError::PermDenied);
    }
    let (old_parent, old_leaf) = split_parent_and_leaf(&old_normalized)?;
    let (new_parent, new_leaf) = split_parent_and_leaf(&new_normalized)?;
    ensure_directory_exists(&new_parent)?;

    let (src_blob_id, src_kind) = path_entry(&old_normalized)?;
    check_name_change(&old_normalized, Some(&src_blob_id), pid)?;
    check_name_change(&new_normalized, path_entry(&new_normalized).ok().map(|(blob, _)| blob).as_ref(), pid)?;
    let src_is_dir = src_kind == PATH_INDEX_KIND_DIR || blob_is_directory_by_id(&src_blob_id);
    if src_is_dir
        && new_normalized.len() > old_normalized.len()
        && new_normalized.starts_with(&old_normalized)
        && new_normalized[old_normalized.len()] == b'/'
    {
        return Err(FsBridgeError::Invalid);
    }

    let replaced = match path_entry(&new_normalized) {
        // Two names of the same file: POSIX leaves both in place.
        Ok((dst_blob_id, _)) if dst_blob_id == src_blob_id => return Ok(0),
        Ok((dst_blob_id, dst_kind)) => {
            let dst_is_dir =
                dst_kind == PATH_INDEX_KIND_DIR || blob_is_directory_by_id(&dst_blob_id);
            if src_is_dir != dst_is_dir {
                return if src_is_dir {
                    Err(FsBridgeError::NotDir)
                } else {
                    Err(FsBridgeError::IsDir)
                };
            }
            if dst_is_dir && !load_path_index(&new_normalized)?.is_empty() {
                return Err(FsBridgeError::NotEmpty);
            }
            Some((dst_blob_id, dst_kind))
        }
        Err(FsBridgeError::NotFound) => None,
        Err(err) => return Err(err),
    };

    if !src_is_dir {
        crate::security::activity::renaming(&old_normalized, &new_normalized, &src_blob_id, replaced.as_ref().map(|(blob, _)| blob), pid);
    }
    // Whatever the instant at which a save freezes the directories, the file has a name,
    // and a replaced target is either still there or already the new file.
    if old_parent == new_parent {
        change_directory(&new_parent, |index| {
            index.remove(&old_leaf)?;
            set_entry(index, &new_leaf, src_blob_id, src_kind)
        })?;
    } else {
        upsert_parent_entry(&new_parent, &new_leaf, src_blob_id, src_kind)?;
        remove_parent_entry(&old_parent, &old_leaf)?;
    }
    if src_is_dir {
        crate::syscall::fs_bridge::cwd::directory_renamed(&old_normalized, &new_normalized);
    }
    if let Some((dst_blob_id, dst_kind)) = replaced {
        name_removed(dst_blob_id, dst_kind, pid)?;
    }
    Ok(0)
}

/// `renameat(olddirfd, oldpath, newdirfd, newpath)`.
#[inline]
pub fn fs_renameat(
    olddirfd: i32,
    old_path: &[u8],
    newdirfd: i32,
    new_path: &[u8],
    pid: u32,
) -> Result<i64, FsBridgeError> {
    if !is_fs_ready() {
        return Err(FsBridgeError::NotReady);
    }
    let old_resolved = resolve_dirfd_path(olddirfd, old_path, pid)?;
    let new_resolved = resolve_dirfd_path(newdirfd, new_path, pid)?;
    fs_rename(&old_resolved, &new_resolved, pid)
}

/// `link(oldpath, newpath)`.
#[inline]
pub fn fs_link(old_path: &[u8], new_path: &[u8], pid: u32) -> Result<i64, FsBridgeError> {
    fs_link_with_follow(old_path, new_path, true, pid)
}

/// `linkat(olddirfd, oldpath, newdirfd, newpath, flags)`.
#[inline]
pub fn fs_linkat(
    olddirfd: i32,
    old_path: &[u8],
    newdirfd: i32,
    new_path: &[u8],
    flags: u32,
    pid: u32,
) -> Result<i64, FsBridgeError> {
    pub const AT_SYMLINK_FOLLOW: u32 = 0x400;
    if !is_fs_ready() {
        return Err(FsBridgeError::NotReady);
    }
    if flags & !AT_SYMLINK_FOLLOW != 0 {
        return Err(FsBridgeError::Invalid);
    }
    let old_resolved = resolve_dirfd_path(olddirfd, old_path, pid)?;
    let new_resolved = resolve_dirfd_path(newdirfd, new_path, pid)?;
    fs_link_with_follow(&old_resolved, &new_resolved, flags & AT_SYMLINK_FOLLOW != 0, pid)
}

#[cfg(test)]
mod fix10_fs_security_tests {
    use super::*;

    #[test]
    fn fix10_protected_system_paths_and_nonroot_write_guard() {
        assert!(is_protected_system_path(b"/etc/shadow"));
        assert!(is_protected_system_path(b"/sbin/exo-init-server"));
        assert!(is_protected_system_path(b"/bin/exosh"));
        assert!(is_protected_system_path(b"/boot/kernel"));
        assert!(!is_protected_system_path(b"/tmp/test.txt"));
        assert!(!is_protected_system_path(b"/home/user/Notes/note.txt"));

        let pid = 4100u32;
        crate::security::zero_trust::clear_process_restrictions(pid);

        // Non-root callers MUST be denied writes to protected system hierarchies.
        assert_eq!(
            check_fs_mutation_access_with_root(b"/etc/passwd", pid, false),
            Err(FsBridgeError::PermDenied)
        );
        assert_eq!(
            check_fs_mutation_access_with_root(b"/sbin/exo-shield", pid, false),
            Err(FsBridgeError::PermDenied)
        );
        // User-writable hierarchies remain writable for non-root callers.
        assert_eq!(
            check_fs_mutation_access_with_root(b"/tmp/user_ok.txt", pid, false),
            Ok(())
        );
        assert_eq!(
            check_fs_mutation_access_with_root(b"/home/user/note.txt", pid, false),
            Ok(())
        );
        // Root may write system paths unless FS_READONLY/SANDBOX_FULL is active.
        assert_eq!(
            check_fs_mutation_access_with_root(b"/etc/passwd", pid, true),
            Ok(())
        );
        assert!(crate::security::zero_trust::quarantine_process(pid));
        assert_eq!(
            check_fs_mutation_access_with_root(b"/tmp/user_ok.txt", pid, true),
            Err(FsBridgeError::PermDenied)
        );
        crate::security::zero_trust::clear_process_restrictions(pid);
    }

    #[test]
    fn fix10_open_o_nofollow_rejects_symlink_with_eloop() {
        unsafe {
            crate::syscall::fs_bridge::fs_bridge_init();
        }
        let _ = ensure_root_directory();
        let _ = fs_mkdir(b"/tmp", 0o777, 0);
        // Create target file and symlink pointing to it
        let fd = fs_open(
            b"/tmp/fix10_target",
            open_flags::O_RDWR | open_flags::O_CREAT | open_flags::O_TRUNC,
            0o644,
            0,
        )
        .expect("create target");
        let _ = crate::syscall::fs_bridge::fs_close(fd as u32, 0);
        let _ = fs_unlink(b"/tmp/fix10_link", 0);
        fs_symlink(b"/tmp/fix10_target", b"/tmp/fix10_link", 0).expect("create symlink");

        // Opening symlink WITH O_NOFOLLOW MUST fail with FsBridgeError::Loop (-ELOOP).
        let res = fs_open(
            b"/tmp/fix10_link",
            open_flags::O_RDONLY | open_flags::O_NOFOLLOW,
            0,
            0,
        );
        assert_eq!(res, Err(FsBridgeError::Loop));

        // Opening symlink WITHOUT O_NOFOLLOW still follows it cleanly.
        let ok_fd = fs_open(b"/tmp/fix10_link", open_flags::O_RDONLY, 0, 0).expect("follow link");
        let _ = crate::syscall::fs_bridge::fs_close(ok_fd as u32, 0);
        let _ = fs_unlink(b"/tmp/fix10_link", 0);
        let _ = fs_unlink(b"/tmp/fix10_target", 0);
    }
}
