//! The size of a file, its room, its save, and copies between files.

use alloc::collections::BTreeMap;
use alloc::vec::Vec;
use core::mem::size_of;
use spin::Mutex;

use crate::fs::exofs::cache::BLOB_CACHE;
use crate::fs::exofs::core::{BlobId, ExofsError};
use crate::fs::exofs::syscall::object_fd::{open_flags, OBJECT_TABLE};
use crate::fs::exofs::syscall::{blob_load, blob_names, object_store};
use crate::syscall::validation::{copy_from_user, copy_to_user, read_user_typed, write_user_typed};
use super::super::{
    FALLOC_FL_KEEP_SIZE, FsBridgeError, KernelFdKind, PSEUDO_EVENTFD_TAG, PSEUDO_INOTIFY_TAG,
    PSEUDO_NET_SOCKET_TAG, PSEUDO_PIPE_TAG, PSEUDO_SOCKET_TAG, blob_to_change, check_content_change,
    exofs_to_bridge_error, fd, is_fs_ready, is_pseudo_blob, path_entry, read_signed_offset,
    removable, resolve_fd, resolve_path_with_symlinks, save_now, PATH_INDEX_KIND_DIR,
};
use super::blobs::{
    blob_len, ensure_blob_exists, read_blob_bytes_at, refuse_stream, resize_regular_blob,
    write_blob_bytes_at,
};

/// `truncate(path, length)`.
#[inline]
pub fn fs_truncate(path: &[u8], length: u64, pid: u32) -> Result<i64, FsBridgeError> {
    if !is_fs_ready() {
        return Err(FsBridgeError::NotReady);
    }
    if let Some(place) = removable::find(path, true) {
        return removable::set_size(&place, length, pid);
    }
    let _names = blob_names::lock_names();
    let normalized_path = resolve_path_with_symlinks(path, true, false)?;
    let (existing, kind) = path_entry(&normalized_path)?;
    check_content_change(&normalized_path, &existing, pid)?;
    if kind == PATH_INDEX_KIND_DIR {
        return Err(FsBridgeError::IsDir);
    }
    let was = crate::security::activity::opening(&normalized_path, Some(&existing), false, true, pid);
    let blob_id = blob_to_change(&normalized_path, true, pid)?;
    let done = resize_regular_blob(blob_id, length);
    if let Some(was) = was {
        crate::security::activity::closed(&blob_id, was, pid);
    }
    done.map(|()| 0)
}

/// `ftruncate(fd, length)`.
#[inline]
pub fn fs_ftruncate(fd: u32, length: u64, pid: u32) -> Result<i64, FsBridgeError> {
    if !is_fs_ready() {
        return Err(FsBridgeError::NotReady);
    }
    let obj_fd = resolve_fd(pid, fd)?.handle;
    let entry = OBJECT_TABLE.get(obj_fd).map_err(exofs_to_bridge_error)?;
    if let Some((place, is_directory)) = removable::opened(&entry.blob_id) {
        if is_directory {
            return Err(FsBridgeError::IsDir);
        }
        return if entry.can_write() { removable::set_size(&place, length, pid) } else { Err(FsBridgeError::Invalid) };
    }
    if !entry.can_write() {
        return Err(FsBridgeError::PermDenied);
    }
    if is_pseudo_blob(&entry.blob_id, PSEUDO_PIPE_TAG)
        || is_pseudo_blob(&entry.blob_id, PSEUDO_SOCKET_TAG)
        || is_pseudo_blob(&entry.blob_id, PSEUDO_NET_SOCKET_TAG)
        || is_pseudo_blob(&entry.blob_id, PSEUDO_EVENTFD_TAG)
        || is_pseudo_blob(&entry.blob_id, PSEUDO_INOTIFY_TAG)
    {
        return Err(FsBridgeError::Invalid);
    }
    resize_regular_blob(entry.blob_id, length)?;
    OBJECT_TABLE
        .set_size(obj_fd, length)
        .map_err(exofs_to_bridge_error)?;
    Ok(0)
}

/// `fsync(fd)` / `fdatasync(fd)`.
///
/// Both save everything that changed: a file is only safe together with the directories
/// that lead to it, and a full save is a single atomic step anyway.
#[inline]
pub fn fs_fsync(fd: u32, data_only: bool, pid: u32) -> Result<i64, FsBridgeError> {
    if !is_fs_ready() {
        return Err(FsBridgeError::NotReady);
    }
    let _ = data_only;
    let entry = OBJECT_TABLE
        .get(resolve_fd(pid, fd)?.handle)
        .map_err(exofs_to_bridge_error)?;
    if let Some((place, _)) = removable::opened(&entry.blob_id) {
        return removable::sync(&place);
    }
    save_now()
}

/// `copy_file_range`.
#[inline]
pub fn fs_copy_file_range(
    fd_in: u32,
    off_in_ptr: u64,
    fd_out: u32,
    off_out_ptr: u64,
    len: usize,
    flags: u32,
    pid: u32,
) -> Result<i64, FsBridgeError> {
    if !is_fs_ready() {
        return Err(FsBridgeError::NotReady);
    }
    if flags != 0 {
        return Err(FsBridgeError::Invalid);
    }
    let in_fd = resolve_fd(pid, fd_in)?.handle;
    let out_fd = resolve_fd(pid, fd_out)?.handle;
    let in_entry = OBJECT_TABLE.get(in_fd).map_err(exofs_to_bridge_error)?;
    let out_entry = OBJECT_TABLE.get(out_fd).map_err(exofs_to_bridge_error)?;
    if !in_entry.can_read() || !out_entry.can_write() {
        return Err(FsBridgeError::PermDenied);
    }
    if [&in_entry, &out_entry].into_iter().any(|entry| removable::opened(&entry.blob_id).is_some()) {
        // Programs then read and write.
        return Err(FsBridgeError::Errno(exo_abi::errno::EXDEV as i16));
    }
    if [&in_entry, &out_entry].into_iter().any(|entry| KernelFdKind::classify(entry.blob_id).is_stream()) {
        return Err(FsBridgeError::Invalid);
    }

    let in_offset = if off_in_ptr == 0 {
        in_entry.cursor
    } else {
        read_signed_offset(off_in_ptr)?
    };
    let out_offset = if off_out_ptr == 0 {
        out_entry.cursor
    } else {
        read_signed_offset(off_out_ptr)?
    };

    let data = read_blob_bytes_at(in_entry.blob_id, in_offset, len)?;
    if data.is_empty() {
        return Ok(0);
    }
    let written = write_blob_bytes_at(out_entry.blob_id, out_offset, &data)? as u64;
    if off_in_ptr == 0 {
        OBJECT_TABLE
            .set_cursor(in_fd, in_offset.saturating_add(written))
            .map_err(exofs_to_bridge_error)?;
    } else {
        write_user_typed(off_in_ptr, (in_offset.saturating_add(written)) as i64)
            .map_err(|_| FsBridgeError::Fault)?;
    }
    if off_out_ptr == 0 {
        OBJECT_TABLE
            .set_cursor(out_fd, out_offset.saturating_add(written))
            .map_err(exofs_to_bridge_error)?;
    } else {
        write_user_typed(off_out_ptr, (out_offset.saturating_add(written)) as i64)
            .map_err(|_| FsBridgeError::Fault)?;
    }
    OBJECT_TABLE
        .set_size(
            out_fd,
            blob_len(&out_entry.blob_id).map_err(exofs_to_bridge_error)? as u64,
        )
        .map_err(exofs_to_bridge_error)?;
    Ok(written as i64)
}

/// `sendfile(out_fd, in_fd, offset, count)`.
#[inline]
pub fn fs_sendfile(
    out_fd: u32,
    in_fd: u32,
    offset_ptr: u64,
    count: usize,
    pid: u32,
) -> Result<i64, FsBridgeError> {
    if !is_fs_ready() {
        return Err(FsBridgeError::NotReady);
    }
    let in_fd = resolve_fd(pid, in_fd)?.handle;
    let out_fd = resolve_fd(pid, out_fd)?.handle;
    let in_entry = OBJECT_TABLE.get(in_fd).map_err(exofs_to_bridge_error)?;
    let out_entry = OBJECT_TABLE.get(out_fd).map_err(exofs_to_bridge_error)?;
    if !in_entry.can_read() || !out_entry.can_write() {
        return Err(FsBridgeError::PermDenied);
    }
    let not_a_file = |blob: &BlobId| removable::opened(blob).is_some() || KernelFdKind::classify(*blob).is_stream();
    if not_a_file(&in_entry.blob_id) || not_a_file(&out_entry.blob_id) {
        // Programs then read and write.
        return Err(FsBridgeError::Invalid);
    }
    let in_offset = if offset_ptr == 0 {
        in_entry.cursor
    } else {
        read_signed_offset(offset_ptr)?
    };
    let out_offset = out_entry.cursor;
    let data = read_blob_bytes_at(in_entry.blob_id, in_offset, count)?;
    if data.is_empty() {
        return Ok(0);
    }
    let written = write_blob_bytes_at(out_entry.blob_id, out_offset, &data)? as u64;
    if offset_ptr == 0 {
        OBJECT_TABLE
            .set_cursor(in_fd, in_offset.saturating_add(written))
            .map_err(exofs_to_bridge_error)?;
    } else {
        write_user_typed(offset_ptr, (in_offset.saturating_add(written)) as i64)
            .map_err(|_| FsBridgeError::Fault)?;
    }
    OBJECT_TABLE
        .set_cursor(out_fd, out_offset.saturating_add(written))
        .map_err(exofs_to_bridge_error)?;
    OBJECT_TABLE
        .set_size(
            out_fd,
            blob_len(&out_entry.blob_id).map_err(exofs_to_bridge_error)? as u64,
        )
        .map_err(exofs_to_bridge_error)?;
    Ok(written as i64)
}

/// `fallocate(fd, mode, offset, len)`.
#[inline]
pub fn fs_fallocate(
    fd: u32,
    mode: u32,
    offset: u64,
    len: u64,
    pid: u32,
) -> Result<i64, FsBridgeError> {
    if !is_fs_ready() {
        return Err(FsBridgeError::NotReady);
    }
    if len == 0 || mode & !FALLOC_FL_KEEP_SIZE != 0 {
        return Err(FsBridgeError::Invalid);
    }
    let obj_fd = resolve_fd(pid, fd)?.handle;
    let entry = OBJECT_TABLE.get(obj_fd).map_err(exofs_to_bridge_error)?;
    if !entry.can_write() {
        return Err(FsBridgeError::PermDenied);
    }
    if removable::opened(&entry.blob_id).is_some() {
        return Err(FsBridgeError::OpNotSupp);
    }
    refuse_stream(&entry.blob_id)?;
    let end = offset.checked_add(len).ok_or(FsBridgeError::Invalid)?;
    if mode & FALLOC_FL_KEEP_SIZE == 0
        && end > blob_len(&entry.blob_id).map_err(exofs_to_bridge_error)? as u64
    {
        resize_regular_blob(entry.blob_id, end)?;
        OBJECT_TABLE
            .set_size(obj_fd, end)
            .map_err(exofs_to_bridge_error)?;
    } else {
        ensure_blob_exists(entry.blob_id)?;
    }
    Ok(0)
}

/// `posix_fadvise/fadvise64`.
#[inline]
pub fn fs_fadvise64(
    fd: u32,
    offset: u64,
    len: u64,
    advice: u32,
    pid: u32,
) -> Result<i64, FsBridgeError> {
    if !is_fs_ready() {
        return Err(FsBridgeError::NotReady);
    }
    let _ = (offset, len);
    if advice > 5 {
        return Err(FsBridgeError::Invalid);
    }
    let _ = OBJECT_TABLE
        .get(resolve_fd(pid, fd)?.handle)
        .map_err(exofs_to_bridge_error)?;
    Ok(0)
}
