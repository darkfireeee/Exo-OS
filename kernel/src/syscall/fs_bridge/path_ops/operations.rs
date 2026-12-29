//! # syscall/fs_bridge/path_ops/operations.rs — POSIX / VFS operations on files and directories

use super::super::*;
use super::resolution::*;
use alloc::vec::Vec;

use crate::fs::exofs::cache::blob_cache::NameChange;
use crate::fs::exofs::cache::BLOB_CACHE;
use crate::fs::exofs::core::{BlobId, ExofsError};
use crate::fs::exofs::syscall::blob_names;
use crate::fs::exofs::syscall::object_fd::{open_flags, OBJECT_TABLE};
use crate::process::core::tcb::ProcessThread;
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

/// The file that this call of `open` makes, if it makes one. When a fault of the kernel stops the call and it is made again, the name
/// may be there already: `O_EXCL` would refuse the program its own file.
struct NewFile(Option<&'static ProcessThread>);

impl NewFile {
    fn of_this_call() -> Self {
        Self(ProcessThread::current())
    }

    fn will_be(&self, blob: BlobId) {
        self.0.inspect(|thread| *thread.new_file.lock() = blob);
    }

    fn is(&self, blob: &BlobId) -> bool {
        self.0.is_some_and(|thread| *thread.new_file.lock() == *blob)
    }
}

impl Drop for NewFile {
    fn drop(&mut self) {
        self.will_be(BlobId::ZERO);
    }
}

/// `open(path, flags, mode)` → fd.
#[inline]
pub fn fs_open(path: &[u8], flags: u32, mode: u32, pid: u32) -> Result<i64, FsBridgeError> {
    // `O_CREAT | O_EXCL`: a new file, or none. Whatever has the name, a link included, has it.
    let only_new = flags & (open_flags::O_CREAT | open_flags::O_EXCL) == open_flags::O_CREAT | open_flags::O_EXCL;
    let follow = !only_new && flags & open_flags::O_NOFOLLOW == 0;
    if only_new && (is_tty_path(path) || stat_device(path).is_some()) {
        return Err(FsBridgeError::Exists);
    }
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
    if let Some(place) = removable::find(path, follow) {
        return removable::open(place, flags, pid);
    }
    let fd_flags = flags & !O_CLOEXEC;
    if !open_flags::validate(fd_flags) {
        return Err(FsBridgeError::Invalid);
    }

    // Until the file is registered as open, no other program changes a name: the file
    // found here cannot be removed, nor its name be given to another one. Nobody does while the kernel is shared.
    let names = only_alone().is_ok().then(blob_names::lock_names);
    // FIX-10: Honor POSIX O_NOFOLLOW — do not dereference terminal symlink, return -ELOOP.
    let nofollow = (fd_flags & open_flags::O_NOFOLLOW) != 0;
    let found = find_path(path, follow)?;
    let (normalized_path, existing_entry) = (&found.path[..], found.entry);
    if existing_entry.is_none() && fd_flags & open_flags::O_CREAT == 0 {
        return Err(FsBridgeError::NotFound);
    }
    let makes = (fd_flags & open_flags::O_CREAT != 0).then(NewFile::of_this_call);
    // Made by this call, before a fault of the kernel. Nobody has written in it.
    let is_new = existing_entry.is_some_and(|(blob, _)| makes.as_ref().is_some_and(|new| new.is(&blob)));
    // Said under the lock of the names: two programs that ask at once do not both get it.
    if only_new && existing_entry.is_some() && !is_new {
        return Err(FsBridgeError::Exists);
    }
    if nofollow
        && existing_entry
            .map(|(_, kind)| kind == PATH_INDEX_KIND_SYMLINK)
            .unwrap_or(false)
    {
        return Err(FsBridgeError::Loop);
    }
    let mut blob_id = match existing_entry {
        Some((existing_blob_id, _)) => existing_blob_id,
        None => allocate_fresh_file_blob(normalized_path)?,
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

    if only_alone().is_err() {
        // Before anybody is told that the file is open. The settings of a signed system are checked alone.
        if wants_to_change(fd_flags) || existing_entry.is_none() || are_checked_settings(path, normalized_path)? {
            return Err(FsBridgeError::Alone);
        }
        if !is_dir {
            content_is_there(&blob_id)?;
        }
    }

    if wants_to_change(fd_flags) {
        check_fs_mutation_access(normalized_path, pid)?;
    }
    let will_write = open_flags::can_write(fd_flags) || (fd_flags & open_flags::O_TRUNC) != 0;
    if is_new {
        files::made(pid, &blob_id);
        crate::security::activity::made(normalized_path, &blob_id, pid);
    } else if exists {
        // A token for this place is enough to write there, or to read the log.
        use crate::security::capability::places::{may_change, may_read};
        let reads_by_right = open_flags::can_read(fd_flags) && !may_read(pid, normalized_path);
        let writes_by_right = will_write && !may_change(pid, normalized_path);
        check_open(&blob_id, reads_by_right, writes_by_right, pid)?;
        let is_socket = stored_mode(&blob_id).is_some_and(|mode| mode & S_IFMT == S_IFSOCK);
        let wanted = files::wanted(open_flags::can_read(fd_flags), will_write);
        if !is_socket && !wanted.is_empty() {
            files::check(pid, normalized_path, Some(&blob_id), wanted)?;
        }
        if stored_mode(&blob_id).is_some_and(|mode| mode & S_IFMT == S_IFSOCK) {
            const ENXIO: i16 = -6;
            return Err(FsBridgeError::Errno(ENXIO));
        }
    }

    if !exists {
        check_name_change(normalized_path, &found.folder, None, pid)?;
    }
    let was = if is_dir {
        None
    } else {
        let file = exists.then_some(&blob_id);
        crate::security::activity::opening(normalized_path, file, open_flags::can_read(fd_flags), will_write, pid)
    };
    if !exists {
        let effective_mode = S_IFREG | apply_umask(mode, 0o666, pid);
        BLOB_CACHE
            .insert_dirty(blob_id, Vec::new())
            .map_err(exofs_to_bridge_error)?;
        set_up_new_file(blob_id, effective_mode, pid, normalized_path);
        makes.as_ref().inspect(|new| new.will_be(blob_id));
        name_new_blob(&found.folder, found.name(), blob_id, PATH_INDEX_KIND_FILE)?;
        files::made(pid, &blob_id);
        crate::security::activity::made(normalized_path, &blob_id, pid);
    }
    let truncate = fd_flags & open_flags::O_TRUNC != 0;
    if exists && !is_dir && open_flags::can_write(fd_flags) {
        blob_id = blob_to_change(&found, !truncate, pid)?;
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
        crate::syscall::fs_bridge::cwd::register_dir_path(blob_id, normalized_path);
    } else {
        // S2: Track execution trust and noexec mount origin on regular files.
        let writable = open_flags::can_write(fd_flags) || (fd_flags & open_flags::O_TRUNC) != 0;
        let mut set_bits = 0u8;
        let mut clear_bits = 0u8;
        if is_noexec_mount_path(normalized_path) {
            set_bits |= BLOB_EXEC_NOEXEC_MOUNT;
            clear_bits |= BLOB_EXEC_TRUSTED_SYSTEM;
        }
        if !exists || writable {
            set_bits |= BLOB_EXEC_WRITTEN_RUNTIME;
            clear_bits |= BLOB_EXEC_TRUSTED_SYSTEM;
        } else if is_trusted_system_exec_path(normalized_path)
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
        .open(blob_id, fd_flags, size, pid as u64)
        .map_err(exofs_to_bridge_error)?;
    if is_dir {
        OBJECT_TABLE.set_folder(fd).map_err(exofs_to_bridge_error)?;
    }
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
        .and_then(|()| if reads_a_file { check_setting(path, normalized_path, &blob_id) } else { Ok(()) });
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
        // Before the file is no longer known as that of this call.
        crate::syscall::progress::ends_with(logical_fd as u64);
        Ok(logical_fd as i64)
    } else {
        Ok(fd as i64)
    }
}

/// What `stat` says of a path, and the content that it leads to (nothing for a device or a volume). `follow`: whether
/// a last link is followed.
pub(crate) fn stat_of_path(path: &[u8], follow: bool) -> Result<(LinuxStat, BlobId), FsBridgeError> {
    if !is_fs_ready() {
        return Err(FsBridgeError::NotReady);
    }
    if let Some(stat) = stat_device(path) {
        return Ok((stat, BlobId([0; 32])));
    }
    if let Some(place) = removable::find(path, follow) {
        return Ok((removable::stat(&place)?, BlobId([0; 32])));
    }
    let (blob_id, kind) = find_path(path, follow)?.existing()?;
    let size = blob_len(&blob_id).map_err(exofs_to_bridge_error)? as u64;
    Ok((linux_stat_for_blob_meta(blob_id, size, kind, kind == PATH_INDEX_KIND_DIR), blob_id))
}

/// Same for what a program has open.
pub(crate) fn stat_of_fd(fd: u32, pid: u32) -> Result<(LinuxStat, BlobId), FsBridgeError> {
    if !is_fs_ready() {
        return Err(FsBridgeError::NotReady);
    }
    let obj_fd = resolve_fd(pid, fd)?.handle;
    let entry = OBJECT_TABLE.get(obj_fd).map_err(exofs_to_bridge_error)?;
    if let Some(stat) = device_stat(entry.blob_id).or_else(|| stream_stat(entry.blob_id)) {
        return Ok((stat, entry.blob_id));
    }
    if let Some(stat) = removable::stat_opened(&entry.blob_id) {
        return Ok((stat?, entry.blob_id));
    }
    let kind = if entry.is_folder { PATH_INDEX_KIND_DIR } else { PATH_INDEX_KIND_FILE };
    let size = blob_len(&entry.blob_id).map_err(exofs_to_bridge_error)? as u64;
    Ok((linux_stat_for_blob_meta(entry.blob_id, size, kind, entry.is_folder), entry.blob_id))
}

fn give_stat_of(found: (LinuxStat, BlobId), stat_ptr: u64) -> Result<i64, FsBridgeError> {
    write_user_typed(stat_ptr, found.0).map_err(|_| FsBridgeError::Fault)?;
    Ok(0)
}

/// `stat(path, stat_ptr)`.
#[inline]
pub fn fs_stat(path: &[u8], stat_ptr: u64, _pid: u32) -> Result<i64, FsBridgeError> {
    if stat_ptr == 0 {
        return Err(FsBridgeError::Fault);
    }
    give_stat_of(stat_of_path(path, true)?, stat_ptr)
}

/// `lstat(path, stat_ptr)` — does not follow the terminal symlink.
#[inline]
pub fn fs_lstat(path: &[u8], stat_ptr: u64, _pid: u32) -> Result<i64, FsBridgeError> {
    if stat_ptr == 0 {
        return Err(FsBridgeError::Fault);
    }
    give_stat_of(stat_of_path(path, false)?, stat_ptr)
}

/// `fstat(fd, stat_ptr)`.
#[inline]
pub fn fs_fstat(fd: u32, stat_ptr: u64, pid: u32) -> Result<i64, FsBridgeError> {
    if stat_ptr == 0 {
        return Err(FsBridgeError::Fault);
    }
    give_stat_of(stat_of_fd(fd, pid)?, stat_ptr)
}

/// The name is there: without its content, this is a damaged disk and not an empty file.
fn content_is_there(blob_id: &BlobId) -> Result<(), FsBridgeError> {
    match crate::fs::exofs::syscall::blob_load::is_there(blob_id) {
        Ok(true) => Ok(()),
        Ok(false) => Err(exofs_to_bridge_error(ExofsError::IoError)),
        Err(error) => Err(exofs_to_bridge_error(error)),
    }
}

/// Whether this way to open a file may change it, or make it.
pub fn wants_to_change(flags: u32) -> bool {
    open_flags::can_write(flags) || flags & (open_flags::O_CREAT | open_flags::O_TRUNC) != 0
}

fn are_checked_settings(asked: &[u8], found: &[u8]) -> Result<bool, FsBridgeError> {
    use crate::security::integrity_check::system_files::is_checked;
    Ok(is_checked(found) || is_checked(&absolute_path(asked)?))
}

/// With a signed system, the settings that say what programs may do are only read if they are the
/// signed ones: at the path that is asked for, and at the one that the links lead to.
pub(crate) fn check_setting(asked: &[u8], found: &[u8], blob_id: &BlobId) -> Result<(), FsBridgeError> {
    // The program that asks is not guilty: the disk was changed while the machine was off.
    use crate::arch::x86_64::terminal::debug_write;
    use crate::security::integrity_check::system_files::may_read;

    let asked = absolute_path(asked)?;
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
    // From here to the end, no other program changes a name.
    let _names = blob_names::lock_names();
    let found = find_path(path, false)?;
    if found.is_root() {
        return Err(FsBridgeError::Exists);
    }
    check_name_change(&found.path, &found.folder, None, pid)?;
    if found.entry.is_some() {
        return Err(FsBridgeError::Exists);
    }
    let blob_id = allocate_fresh_file_blob(&found.path)?;
    let effective_mode = S_IFDIR | apply_umask(mode, 0o777, pid);
    insert_empty_directory(blob_id, &found.folder)?;
    set_up_new_file(blob_id, effective_mode, pid, &found.path);
    name_new_blob(&found.folder, found.name(), blob_id, PATH_INDEX_KIND_DIR)?;
    files::made(pid, &blob_id);
    crate::syscall::fs_bridge::cwd::register_dir_path(blob_id, &found.path);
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
    let found = find_path(path, false)?;
    let (blob_id, kind) = found.existing()?;
    if found.is_root() {
        return Err(FsBridgeError::PermDenied);
    }
    check_name_change(&found.path, &found.folder, Some(&blob_id), pid)?;
    // Not loaded to find out: a file may be larger than one allocation.
    if kind != PATH_INDEX_KIND_DIR {
        return Err(FsBridgeError::NotDir);
    }
    if count_names(&blob_id)? != 0 {
        return Err(FsBridgeError::NotEmpty);
    }
    // Said before, for a fault between the two: a save only frees what has no name any more.
    blob_names::request_removal(blob_id);
    take_name(&found.folder, found.name())?;
    name_removed(blob_id, pid)?;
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
    let found = find_path(path, false)?;
    let (blob_id, kind) = found.existing()?;
    if found.is_root() {
        return Err(FsBridgeError::PermDenied);
    }
    check_name_change(&found.path, &found.folder, Some(&blob_id), pid)?;
    // The content is not needed: a file whose data is missing can still be removed.
    if kind == PATH_INDEX_KIND_DIR {
        return Err(FsBridgeError::IsDir);
    }
    crate::security::activity::removing(&found.path, &blob_id, pid);
    // Said before, for a fault between the two: a save only frees what has no name any more.
    blob_names::request_removal(blob_id);
    take_name(&found.folder, found.name())?;
    name_removed(blob_id, pid)?;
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
    let old = find_path(old_path, false)?;
    let (src_blob_id, src_kind) = old.existing()?;
    let new = find_path(new_path, false)?;
    let (old_normalized, new_normalized) = (&old.path[..], &new.path[..]);
    if old_normalized == new_normalized {
        return Ok(0);
    }
    if old.is_root() || new.is_root() {
        return Err(FsBridgeError::PermDenied);
    }
    check_name_change(old_normalized, &old.folder, Some(&src_blob_id), pid)?;
    check_name_change(new_normalized, &new.folder, new.entry.map(|(blob, _)| blob).as_ref(), pid)?;
    let src_is_dir = src_kind == PATH_INDEX_KIND_DIR;
    if src_is_dir
        && new_normalized.len() > old_normalized.len()
        && new_normalized.starts_with(old_normalized)
        && new_normalized[old_normalized.len()] == b'/'
    {
        return Err(FsBridgeError::Invalid);
    }

    let replaced = match new.entry {
        // Two names of the same file: POSIX leaves both in place.
        Some((dst_blob_id, _)) if dst_blob_id == src_blob_id => return Ok(0),
        Some((dst_blob_id, dst_kind)) => {
            let dst_is_dir = dst_kind == PATH_INDEX_KIND_DIR;
            if src_is_dir != dst_is_dir {
                return if src_is_dir {
                    Err(FsBridgeError::NotDir)
                } else {
                    Err(FsBridgeError::IsDir)
                };
            }
            if dst_is_dir && count_names(&dst_blob_id)? != 0 {
                return Err(FsBridgeError::NotEmpty);
            }
            Some(dst_blob_id)
        }
        None => None,
    };

    if !src_is_dir {
        crate::security::activity::renaming(old_normalized, new_normalized, &src_blob_id, replaced.as_ref(), pid);
    }
    // Whatever the instant at which a save freezes the directories, the file has a name,
    // and a replaced target is either still there or already the new file.
    let new_name = NameChange::Give(new.name(), blob_id_to_object_id(src_blob_id), src_kind);
    replaced.into_iter().for_each(blob_names::request_removal);
    if old.folder == new.folder {
        change_names(&new.folder, &[NameChange::Take(old.name()), new_name])?;
    } else {
        move_name(&old.folder, NameChange::Take(old.name()), &new.folder, new_name)?;
    }
    if src_is_dir {
        crate::syscall::fs_bridge::cwd::directory_renamed(old_normalized, new_normalized);
    }
    if let Some(dst_blob_id) = replaced {
        name_removed(dst_blob_id, pid)?;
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
