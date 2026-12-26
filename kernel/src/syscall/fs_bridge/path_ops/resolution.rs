//! # syscall/fs_bridge/path_ops/resolution.rs — Path resolution, normalization and indexing

use super::super::*;
use alloc::vec::Vec;
use core::mem::size_of;

use crate::fs::exofs::cache::BLOB_CACHE;
use crate::fs::exofs::core::{BlobId, ExofsError, ObjectId};
use crate::fs::exofs::path::path_component::{PathComponent, PathComponentBuf};
use crate::fs::exofs::path::path_index::{
    find_raw_entry, PathIndex, PathIndexHeader, PATH_INDEX_MAGIC, PATH_INDEX_VERSION,
};
use crate::fs::exofs::path::symlink::{is_valid_symlink_target, SYMLINK_MAX_DEPTH};
use crate::fs::exofs::syscall::{blob_load, blob_names, object_store};

#[inline]
pub fn validate_path(path: &[u8]) -> Result<(), FsBridgeError> {
    if path.is_empty() || path.len() > 4096 || path.contains(&0) {
        return Err(FsBridgeError::BadPath);
    }
    Ok(())
}

#[inline]
pub fn normalize_path_buf(path: &[u8]) -> Result<PathComponentBuf, FsBridgeError> {
    validate_path(path)?;
    let mut buf = PathComponentBuf::from_path(path).map_err(exofs_to_bridge_error)?;
    buf.normalize().map_err(exofs_to_bridge_error)?;
    Ok(buf)
}

#[inline]
pub fn path_buf_to_bytes(buf: &PathComponentBuf) -> Result<Vec<u8>, FsBridgeError> {
    buf.to_bytes().map_err(exofs_to_bridge_error)
}

#[inline]
pub fn normalized_path_bytes(path: &[u8]) -> Result<Vec<u8>, FsBridgeError> {
    let buf = normalize_path_buf(path)?;
    path_buf_to_bytes(&buf)
}

#[inline]
pub fn split_parent_and_leaf(path: &[u8]) -> Result<(Vec<u8>, PathComponent), FsBridgeError> {
    let buf = normalize_path_buf(path)?;
    let leaf = buf.last().cloned().ok_or(FsBridgeError::BadPath)?;
    let mut parent_buf = PathComponentBuf::new();
    for comp in buf.parent() {
        parent_buf
            .push(comp.clone())
            .map_err(exofs_to_bridge_error)?;
    }
    let parent_path = path_buf_to_bytes(&parent_buf)?;
    Ok((parent_path, leaf))
}

#[inline]
pub fn blob_id_for_path(path: &[u8]) -> Result<BlobId, FsBridgeError> {
    validate_path(path)?;
    Ok(BlobId::from_bytes_blake3(path))
}

#[inline]
pub fn blob_id_to_object_id(blob_id: BlobId) -> ObjectId {
    ObjectId(*blob_id.as_bytes())
}

#[inline]
pub fn object_id_to_blob_id(object_id: ObjectId) -> BlobId {
    BlobId(*object_id.as_bytes())
}

#[inline]
pub fn ensure_root_directory() -> Result<(), FsBridgeError> {
    let root_blob = blob_id_for_path(b"/")?;
    if BLOB_CACHE.contains(&root_blob) {
        return Ok(());
    }
    if !blob_load::load_into_cache(&root_blob).map_err(exofs_to_bridge_error)? {
        let dir_index = PathIndex::new_with_key(ObjectId::default(), directory_mount_key());
        let bytes = dir_index.serialize().map_err(exofs_to_bridge_error)?;
        // Another program may have created it meanwhile, and even saved it.
        let still_missing = || object_store::stored_state(&root_blob).is_none();
        BLOB_CACHE
            .insert_if_absent(root_blob, bytes, true, still_missing)
            .map_err(exofs_to_bridge_error)?;
    }
    if !blob_is_directory_by_id(&root_blob) {
        return Err(FsBridgeError::NotDir);
    }
    Ok(())
}

/// Serialized list of a directory, from the cache or the disk.
fn directory_list(blob_id: &BlobId) -> Result<alloc::sync::Arc<[u8]>, FsBridgeError> {
    // The header first: a path may go through a large file, which cannot be loaded in one
    // piece, and does not have to be.
    let header = blob_load::read_at(blob_id, 0, size_of::<PathIndexHeader>())
        .map_err(exofs_to_bridge_error)?;
    if !blob_is_directory(&header) {
        return Err(FsBridgeError::NotDir);
    }
    let list = blob_load::content(blob_id)
        .map_err(exofs_to_bridge_error)?
        .ok_or(FsBridgeError::NotFound)?;
    if !blob_is_directory(&list) {
        return Err(FsBridgeError::NotDir);
    }
    Ok(list)
}

/// Finds one name in a directory.
fn find_in_directory(
    directory: &BlobId,
    name: &PathComponent,
) -> Result<Option<(BlobId, u8)>, FsBridgeError> {
    let list = directory_list(directory)?;
    let found = find_raw_entry(&list, name.as_bytes()).map_err(exofs_to_bridge_error)?;
    Ok(found.map(|(object, kind)| (object_id_to_blob_id(object), kind)))
}

/// Blob holding the list of the directory `path` (normalized, without symlinks).
///
/// The directories are followed from the root, never guessed from the path: a renamed
/// directory keeps the blob it was created with.
pub fn directory_blob(path: &[u8]) -> Result<BlobId, FsBridgeError> {
    let mut current = blob_id_for_path(b"/")?;
    for name in normalize_path_buf(path)?.iter() {
        let (blob_id, kind) = find_in_directory(&current, name)?.ok_or(FsBridgeError::NotFound)?;
        if kind != PATH_INDEX_KIND_DIR && !blob_is_directory_by_id(&blob_id) {
            return Err(FsBridgeError::NotDir);
        }
        current = blob_id;
    }
    Ok(current)
}

#[inline]
pub fn load_path_index(path: &[u8]) -> Result<PathIndex, FsBridgeError> {
    load_directory(&directory_blob(path)?)
}

fn load_directory(directory: &BlobId) -> Result<PathIndex, FsBridgeError> {
    PathIndex::from_bytes(&directory_list(directory)?).map_err(exofs_to_bridge_error)
}

fn store_directory(directory: BlobId, index: &PathIndex) -> Result<(), FsBridgeError> {
    let bytes = index.serialize().map_err(exofs_to_bridge_error)?;
    BLOB_CACHE
        .insert_dirty(directory, bytes)
        .map_err(exofs_to_bridge_error)
}

#[inline]
pub fn ensure_directory_exists(path: &[u8]) -> Result<(), FsBridgeError> {
    if path == b"/" {
        return ensure_root_directory();
    }

    match path_entry(path) {
        Ok((blob_id, kind)) => {
            if kind == PATH_INDEX_KIND_DIR || blob_is_directory_by_id(&blob_id) {
                Ok(())
            } else {
                Err(FsBridgeError::NotDir)
            }
        }
        Err(err) => Err(err),
    }
}

/// Allocates a `BlobId` for a newly created file, directory, symlink or FIFO.
///
/// The identifier derived from the path is used unless it is still in use: by the file
/// that had this path before being renamed, by an open or unsaved file, or by a removed
/// file whose blocks are not free yet. Then a unique one is derived from the path.
#[inline]
pub fn allocate_fresh_file_blob(normalized_path: &[u8]) -> Result<BlobId, FsBridgeError> {
    let base = blob_id_for_path(normalized_path)?;
    if !blob_id_in_use(&base)? {
        return Ok(base);
    }
    loop {
        let gen = NEXT_UNLINK_GEN.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        let mut key = Vec::new();
        key.try_reserve(normalized_path.len() + 16)
            .map_err(|_| FsBridgeError::NoMemory)?;
        key.extend_from_slice(normalized_path);
        key.extend_from_slice(b"\0gen:");
        key.extend_from_slice(&gen.to_le_bytes());
        let candidate = BlobId::from_bytes_blake3(&key);
        if !blob_id_in_use(&candidate)? {
            return Ok(candidate);
        }
    }
}

/// Resolves a `(dirfd, path)` pair per POSIX `*at` semantics:
/// - `AT_FDCWD` or absolute `path`: returns `path` as-is.
/// - `dirfd >= 0` + relative `path`: resolves directory path from `dirfd` and joins.
#[inline]
pub fn resolve_dirfd_path(
    dirfd: i32,
    path: &[u8],
    pid: u32,
) -> Result<Vec<u8>, FsBridgeError> {
    if dirfd == AT_FDCWD || path.starts_with(b"/") {
        let mut out = Vec::new();
        out.try_reserve(path.len())
            .map_err(|_| FsBridgeError::NoMemory)?;
        out.extend_from_slice(path);
        return Ok(out);
    }
    if dirfd < 0 {
        return Err(FsBridgeError::BadFd);
    }
    let resolved = resolve_fd(pid, dirfd as u32)?;
    if is_tty_handle(resolved.handle) {
        return Err(FsBridgeError::NotDir);
    }
    let entry = crate::fs::exofs::syscall::object_fd::OBJECT_TABLE
        .get(resolved.handle)
        .map_err(exofs_to_bridge_error)?;
    let base = match removable::opened(&entry.blob_id) {
        Some((place, true)) => place.full_path(),
        Some(_) => return Err(FsBridgeError::NotDir),
        None if !blob_is_directory_by_id(&entry.blob_id) => return Err(FsBridgeError::NotDir),
        None => crate::syscall::fs_bridge::cwd::dir_path_for_blob(&entry.blob_id)
            .ok_or(FsBridgeError::NotFound)?,
    };
    let mut joined = Vec::new();
    joined
        .try_reserve(base.len() + 1 + path.len())
        .map_err(|_| FsBridgeError::NoMemory)?;
    joined.extend_from_slice(&base);
    if !joined.ends_with(b"/") {
        joined.push(b'/');
    }
    joined.extend_from_slice(path);
    Ok(joined)
}

#[inline]
pub fn ensure_directory_chain(path: &[u8]) -> Result<(), FsBridgeError> {
    let _names = blob_names::lock_names();
    let normalized_path = normalized_path_bytes(path)?;
    ensure_root_directory()?;
    if normalized_path == b"/" {
        return Ok(());
    }

    let components = normalize_path_buf(&normalized_path)?;
    let mut current = PathComponentBuf::new();

    for comp in components.iter() {
        let parent_path = path_buf_to_bytes(&current)?;
        let next_comp = comp.clone();
        current
            .push(next_comp.clone())
            .map_err(exofs_to_bridge_error)?;
        let current_path = path_buf_to_bytes(&current)?;

        match path_entry(&current_path) {
            Ok((blob_id, kind)) => {
                if kind == PATH_INDEX_KIND_DIR {
                    continue;
                }

                if !blob_is_directory_by_id(&blob_id) {
                    return Err(FsBridgeError::NotDir);
                }
            }
            Err(FsBridgeError::NotFound) => {
                let blob_id = allocate_fresh_file_blob(&current_path)?;
                insert_empty_directory(blob_id, &parent_path)?;
                name_new_blob(&parent_path, &next_comp, blob_id, PATH_INDEX_KIND_DIR)?;
            }
            Err(err) => return Err(err),
        }
    }

    Ok(())
}

/// Puts the empty list of a new directory in the cache.
pub fn insert_empty_directory(
    blob_id: BlobId,
    parent_path: &[u8],
) -> Result<(), FsBridgeError> {
    let parent_oid = if parent_path == b"/" {
        ObjectId::default()
    } else {
        blob_id_to_object_id(directory_blob(parent_path)?)
    };
    let index = PathIndex::new_with_key(parent_oid, directory_mount_key());
    store_directory(blob_id, &index)
}

/// Changes the list of one directory in a single step.
pub(super) fn change_directory(
    path: &[u8],
    change: impl FnOnce(&mut PathIndex) -> Result<(), ExofsError>,
) -> Result<(), FsBridgeError> {
    let directory = directory_blob(path)?;
    let mut index = load_directory(&directory)?;
    change(&mut index).map_err(exofs_to_bridge_error)?;
    store_directory(directory, &index)
}

/// Gives `leaf` to `child`, replacing the entry of that name if there is one.
pub(super) fn set_entry(
    index: &mut PathIndex,
    leaf: &PathComponent,
    child: BlobId,
    kind: u8,
) -> Result<(), ExofsError> {
    if index.lookup(leaf).is_some() {
        index.remove(leaf)?;
    }
    index.insert(leaf, blob_id_to_object_id(child), kind)
}

#[inline]
pub fn upsert_parent_entry(
    parent_path: &[u8],
    leaf: &PathComponent,
    child_blob_id: BlobId,
    kind: u8,
) -> Result<(), FsBridgeError> {
    change_directory(parent_path, |index| set_entry(index, leaf, child_blob_id, kind))
}

#[inline]
pub fn remove_parent_entry(parent_path: &[u8], leaf: &PathComponent) -> Result<(), FsBridgeError> {
    change_directory(parent_path, |index| index.remove(leaf).map(|_| ()))
}

#[inline]
pub fn directory_mount_key() -> [u8; 16] {
    #[cfg(target_os = "none")]
    {
        crate::fs::exofs::path::path_index::mount_secret_key()
    }

    #[cfg(not(target_os = "none"))]
    {
        [0xA5, 0, 0, 0, 0, 0, 0, 0x5A, 0, 0, 0, 0, 0, 0, 0, 0xC3]
    }
}

#[inline]
pub fn path_index_entry_count(data: &[u8]) -> Option<u32> {
    if data.len() < size_of::<PathIndexHeader>() {
        return None;
    }

    let magic = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
    if magic != PATH_INDEX_MAGIC {
        return None;
    }

    let version = u16::from_le_bytes([data[4], data[5]]);
    if version != PATH_INDEX_VERSION {
        return None;
    }

    Some(u32::from_le_bytes([data[40], data[41], data[42], data[43]]))
}

#[inline]
pub fn blob_is_directory(data: &[u8]) -> bool {
    path_index_entry_count(data).is_some()
}

#[inline]
pub fn blob_is_directory_by_id(blob_id: &BlobId) -> bool {
    // Asked for each read and write: a pipe or a socket is not even looked for on the disk.
    if !KernelFdKind::classify(*blob_id).is_exofs_storage() {
        return false;
    }
    let header_len = size_of::<PathIndexHeader>();
    blob_load::read_at(blob_id, 0, header_len)
        .is_ok_and(|prefix| prefix.len() == header_len && blob_is_directory(&prefix))
}

#[inline]
pub fn path_entry(path: &[u8]) -> Result<(BlobId, u8), FsBridgeError> {
    ensure_root_directory()?;
    if path == b"/" {
        return Ok((blob_id_for_path(path)?, PATH_INDEX_KIND_DIR));
    }
    let (parent_path, leaf) = split_parent_and_leaf(path)?;
    find_in_directory(&directory_blob(&parent_path)?, &leaf)?.ok_or(FsBridgeError::NotFound)
}

/// The path from the root, without `.` nor `..`. Links are not followed.
pub fn absolute_path(path: &[u8]) -> Result<PathComponentBuf, FsBridgeError> {
    if path.starts_with(b"/") {
        return normalize_path_buf(path);
    }
    let pid = crate::syscall::fast_path::syscall_current_pid();
    let mut full_path = crate::syscall::fs_bridge::cwd::current_cwd_for_pid(pid);
    if !full_path.ends_with(b"/") {
        full_path.push(b'/');
    }
    full_path.extend_from_slice(path);
    normalize_path_buf(&full_path)
}

pub fn resolve_path_with_symlinks(
    path: &[u8],
    follow_last: bool,
    allow_missing_final: bool,
) -> Result<Vec<u8>, FsBridgeError> {
    let mut pending = absolute_path(path)?;
    let root = blob_id_for_path(b"/")?;
    let mut resolved = PathComponentBuf::new();
    // Directory that `resolved` leads to.
    let mut directory = root;
    let mut depth = 0usize;
    let mut idx = 0usize;

    ensure_root_directory()?;
    let walker = Walker::new(crate::syscall::fast_path::syscall_current_pid());

    while idx < pending.len() {
        let comp = pending.as_slice()[idx].clone();
        if idx == 1 && removable::is_mount_point(resolved.as_slice()[0].as_bytes(), comp.as_bytes()) {
            // ExoFS knows nothing of what follows, and there are no links there.
            return path_buf_to_bytes(&pending);
        }
        walker.enter(&directory)?;
        let (blob_id, kind) = match find_in_directory(&directory, &comp)? {
            Some(entry) => entry,
            None => {
                let is_last = idx + 1 == pending.len();
                if !allow_missing_final || !is_last {
                    return Err(FsBridgeError::NotFound);
                }
                resolved.push(comp).map_err(exofs_to_bridge_error)?;
                return path_buf_to_bytes(&resolved);
            }
        };

        let is_last = idx + 1 == pending.len();
        if kind == PATH_INDEX_KIND_SYMLINK && (!is_last || follow_last) {
            depth = depth.saturating_add(1);
            if depth > SYMLINK_MAX_DEPTH {
                return Err(FsBridgeError::Loop);
            }

            let raw_target = snapshot_blob(&blob_id)?;
            if !is_valid_symlink_target(&raw_target) {
                return Err(FsBridgeError::Invalid);
            }

            let mut next = if raw_target.starts_with(b"/") {
                normalize_path_buf(&raw_target)?
            } else {
                let mut joined = resolved.clone();
                let target_buf =
                    PathComponentBuf::from_path(&raw_target).map_err(exofs_to_bridge_error)?;
                joined
                    .extend_from(&target_buf)
                    .map_err(exofs_to_bridge_error)?;
                joined
            };

            let mut rem_idx = idx + 1;
            while rem_idx < pending.len() {
                next.push(pending.as_slice()[rem_idx].clone())
                    .map_err(exofs_to_bridge_error)?;
                rem_idx += 1;
            }
            next.normalize().map_err(exofs_to_bridge_error)?;
            pending = next;
            resolved = PathComponentBuf::new();
            directory = root;
            idx = 0;
            continue;
        }

        resolved.push(comp).map_err(exofs_to_bridge_error)?;
        directory = blob_id;
        idx += 1;
    }

    path_buf_to_bytes(&resolved)
}
