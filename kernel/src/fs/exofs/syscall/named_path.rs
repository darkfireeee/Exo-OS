//! named_path.rs — Paths given to the native calls, looked up like the POSIX ones.
//!
//! Both families of calls share one tree of names, held by the directory lists and
//! handled by `syscall/fs_bridge`. Until that layer is started (early boot, tests of the
//! object store alone) there is no tree, and a path is only the key of a blob.

use super::attributes;
use super::object_create::ObjectKind;
use crate::security::capability::{files, questions};
use crate::fs::exofs::cache::blob_cache::BLOB_CACHE;
use crate::fs::exofs::core::{BlobId, ExofsError, ExofsResult};
use crate::syscall::fs_bridge::{self, FsBridgeError};
use crate::syscall::fast_path::syscall_current_pid;
use alloc::vec::Vec;

/// True once paths are looked up in the tree.
pub(super) fn tree_available() -> bool {
    fs_bridge::is_fs_ready()
}

fn from_bridge(err: FsBridgeError) -> ExofsError {
    match err {
        FsBridgeError::NotFound => ExofsError::ObjectNotFound,
        FsBridgeError::Exists => ExofsError::ObjectAlreadyExists,
        FsBridgeError::NotDir => ExofsError::NotADirectory,
        FsBridgeError::IsDir => ExofsError::WrongObjectKind,
        FsBridgeError::NotEmpty => ExofsError::DirectoryNotEmpty,
        FsBridgeError::Loop => ExofsError::TooManySymlinks,
        FsBridgeError::NoSpace => ExofsError::NoSpace,
        FsBridgeError::NoMemory => ExofsError::NoMemory,
        FsBridgeError::PermDenied | FsBridgeError::OpNotPermitted | FsBridgeError::TextBusy => {
            ExofsError::PermissionDenied
        }
        // These calls ask nobody: the program has to have a token already.
        FsBridgeError::Errno(errno) if i64::from(errno) == questions::ASKED => {
            questions::forget(syscall_current_pid());
            ExofsError::PermissionDenied
        }
        FsBridgeError::Invalid | FsBridgeError::BadPath => ExofsError::InvalidArgument,
        _ => ExofsError::IoError,
    }
}

/// Kind stored in a directory list for an object. The values of `ObjectKind` belong to
/// the interface of the native calls and are not the ones used on disk.
pub(super) fn entry_kind(kind: ObjectKind) -> u8 {
    match kind {
        ObjectKind::Directory => fs_bridge::PATH_INDEX_KIND_DIR,
        ObjectKind::Symlink => fs_bridge::PATH_INDEX_KIND_SYMLINK,
        ObjectKind::File | ObjectKind::Snapshot => fs_bridge::PATH_INDEX_KIND_FILE,
    }
}

/// Blob a path leads to, symbolic links followed. `None` if there is no such name.
pub(super) fn find(path: &[u8]) -> ExofsResult<Option<BlobId>> {
    lookup(path, true)
}

/// Same, but a symbolic link at the end of the path is found itself.
pub(super) fn find_itself(path: &[u8]) -> ExofsResult<Option<BlobId>> {
    lookup(path, false)
}

fn lookup(path: &[u8], follow_last: bool) -> ExofsResult<Option<BlobId>> {
    let entry = fs_bridge::resolve_path_with_symlinks(path, follow_last, false)
        .and_then(|path| fs_bridge::path_entry(&path));
    match entry {
        Ok((blob_id, _)) => Ok(Some(blob_id)),
        Err(FsBridgeError::NotFound) => Ok(None),
        Err(err) => Err(from_bridge(err)),
    }
}

/// Identifier a file created under this path would get.
pub(super) fn fresh_blob(path: &[u8]) -> ExofsResult<BlobId> {
    fs_bridge::allocate_fresh_file_blob(path).map_err(from_bridge)
}

/// Refuses to open an existing object to those who may not, like the POSIX calls do.
pub(super) fn check_may_open(path: &[u8], blob: &BlobId, read: bool, write: bool) -> ExofsResult<()> {
    let pid = syscall_current_pid();
    if write {
        let path = fs_bridge::resolve_path_with_symlinks(path, true, false).map_err(from_bridge)?;
        fs_bridge::check_fs_mutation_access(&path, pid).map_err(from_bridge)?;
    }
    fs_bridge::check_open(blob, read, write, pid).map_err(from_bridge)?;
    if files::is_limited(pid) {
        let real = fs_bridge::resolve_path_with_symlinks(path, true, false).map_err(from_bridge)?;
        files::check(pid, &real, Some(blob), files::wanted(read, write)).map_err(from_bridge)?;
    }
    if read {
        fs_bridge::check_setting(path, path, blob).map_err(from_bridge)?;
    }
    Ok(())
}

/// Blob to change when an existing file is opened for writing, see
/// `fs_bridge::blob_to_change`. The names must be locked.
/// Tells what the program that asks is about to do with a file: see `security/activity`.
pub(super) fn opening(path: &[u8], existing: Option<&BlobId>, reads: bool, writes: bool) -> Option<crate::security::activity::shape::Shape> {
    // The name that was given may go through other places than the file.
    let path = fs_bridge::resolve_path_with_symlinks(path, true, existing.is_none()).ok()?;
    crate::security::activity::opening(&path, existing, reads, writes, syscall_current_pid())
}

pub(super) fn open_for_change(path: &[u8], keep_content: bool) -> ExofsResult<BlobId> {
    let path = fs_bridge::resolve_path_with_symlinks(path, true, false).map_err(from_bridge)?;
    let blob_id = fs_bridge::blob_to_change(&path, keep_content, syscall_current_pid())
        .map_err(from_bridge)?;
    fs_bridge::note_written_file(&path, blob_id);
    Ok(blob_id)
}

/// Creates an object under a new name, for the program that asks. The names must be locked, and the name must not
/// exist. A symbolic link gets its target when it is written. `mode`: as for `open`, 0 for the usual one.
pub(super) fn create(path: &[u8], kind: ObjectKind, size: usize, mode: u32) -> ExofsResult<BlobId> {
    let path = fs_bridge::resolve_path_with_symlinks(path, true, true).map_err(from_bridge)?;
    let (parent, leaf) = fs_bridge::split_parent_and_leaf(&path).map_err(from_bridge)?;
    fs_bridge::ensure_directory_exists(&parent).map_err(from_bridge)?;
    let pid = syscall_current_pid();
    fs_bridge::check_name_change(&path, None, pid).map_err(from_bridge)?;
    let blob_id = fresh_blob(&path)?;
    if kind == ObjectKind::Directory {
        fs_bridge::insert_empty_directory(blob_id, &parent).map_err(from_bridge)?;
    } else {
        let mut content: Vec<u8> = Vec::new();
        content
            .try_reserve_exact(size)
            .map_err(|_| ExofsError::NoMemory)?;
        content.resize(size, 0);
        BLOB_CACHE.insert_dirty(blob_id, content)?;
    }
    let mode = match kind {
        ObjectKind::Directory => attributes::S_IFDIR | fs_bridge::cwd::apply_umask(mode, 0o777, pid),
        _ => attributes::S_IFREG | fs_bridge::cwd::apply_umask(mode, 0o666, pid),
    };
    fs_bridge::set_up_new_file(blob_id, mode, pid, &path);
    fs_bridge::name_new_blob(&parent, &leaf, blob_id, entry_kind(kind)).map_err(from_bridge)?;
    files::made(pid, &blob_id);
    crate::security::activity::made(&path, &blob_id, pid);
    if kind != ObjectKind::Directory {
        fs_bridge::note_written_file(&path, blob_id);
    }
    Ok(blob_id)
}

/// Removes a name; the content goes with the last one. Not to be called with the names
/// locked.
pub(super) fn remove(path: &[u8], directory: bool) -> ExofsResult<()> {
    let pid = syscall_current_pid();
    let result = if directory {
        fs_bridge::fs_rmdir(path, pid)
    } else {
        fs_bridge::fs_unlink(path, pid)
    };
    result.map(|_| ()).map_err(from_bridge)
}

/// True if the content of the blob is a list of names.
/// What the entry of the parent says of this path.
pub(super) fn is_directory(path: &[u8]) -> bool {
    is_folder_at(path, false)
}

pub(super) fn is_directory_followed(path: &[u8]) -> bool {
    is_folder_at(path, true)
}

fn is_folder_at(path: &[u8], follow: bool) -> bool {
    fs_bridge::resolve_path_with_symlinks(path, follow, false)
        .and_then(|path| fs_bridge::path_entry(&path))
        .is_ok_and(|(_, kind)| kind == fs_bridge::PATH_INDEX_KIND_DIR)
}
