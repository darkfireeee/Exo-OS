//! `read`, `write` and those that go with them.

use alloc::collections::BTreeMap;
use alloc::vec::Vec;
use core::mem::size_of;
use spin::Mutex;

use crate::fs::exofs::cache::BLOB_CACHE;
use crate::fs::exofs::core::{BlobId, ExofsError};
use crate::fs::exofs::syscall::object_fd::{open_flags, ObjectFdEntry, OBJECT_TABLE};
use crate::fs::exofs::syscall::{blob_load, blob_names};
use crate::scheduler::core::switch::make_room;
use crate::syscall::progress;
use crate::syscall::validation::{copy_from_user, copy_to_user, read_user_typed, write_user_typed};
use super::super::{
    FsBridgeError, KernelFdKind, O_NONBLOCK, PSEUDO_EVENTFD_TAG, 
    PSEUDO_NET_SOCKET_TAG, PSEUDO_PIPE_TAG, PSEUDO_SOCKET_TAG, SEEK_CUR, SEEK_END, SEEK_SET,
    errno_to_fs_error, exofs_to_bridge_error, fd, fd_can_read_flags,
    fd_can_write_flags, is_fs_ready, is_pseudo_blob, is_tty_handle, note_write, read_device,
    io_wait_gen, wait_for_io_event_of, read_event_fd, read_eventfd_to_user, read_pipe_to_user, read_user_bytes, removable, resolve_fd,
    socket_read_to_user, tty_read_bytes, tty_write_from_user, vectored_io, write_device,
    write_eventfd_from_user, write_pipe_bytes, write_unix_socket_bytes,
};
use super::blobs::{blob_len, copy_blob_to_user, read_blob_at, write_blob_at};
use super::shared::{sync_blob_write_to_shared_frames, sync_shared_frames_to_blob};

/// `read(fd, buf, count)` -> bytes read.
/// BRIDGE: `crate::fs::vfs::read(fd, buf_slice)` - enabled when `pub mod fs;`
#[inline]
pub fn fs_read(fd: u32, buf_ptr: u64, count: usize, pid: u32) -> Result<i64, FsBridgeError> {
    if buf_ptr == 0 {
        return Err(FsBridgeError::Fault);
    }
    if count == 0 {
        return Ok(0);
    }
    let resolved = resolve_fd(pid, fd)?;
    if is_tty_handle(resolved.handle) {
        if !fd_can_read_flags(resolved.flags) {
            return Err(FsBridgeError::BadFd);
        }
        return tty_read_bytes(buf_ptr, count, pid);
    }
    if !is_fs_ready() {
        return Err(FsBridgeError::NotReady);
    }

    let obj_fd = resolved.handle;
    let entry = OBJECT_TABLE.get(obj_fd).map_err(exofs_to_bridge_error)?;
    if let Some((place, is_directory)) = removable::opened(&entry.blob_id) {
        if is_directory {
            return Err(FsBridgeError::IsDir);
        }
        return removable::read(&place, obj_fd, &entry, buf_ptr, count, None);
    }
    if !entry.can_read() {
        return Err(FsBridgeError::PermDenied);
    }
    if entry.is_folder {
        return Err(FsBridgeError::IsDir);
    }

    if is_pseudo_blob(&entry.blob_id, PSEUDO_PIPE_TAG) {
        let nonblock = ((resolved.flags | entry.flags) & O_NONBLOCK) != 0;
        return read_pipe_to_user(entry.blob_id, buf_ptr, count, nonblock);
    }

    if is_pseudo_blob(&entry.blob_id, PSEUDO_EVENTFD_TAG) {
        if count < size_of::<u64>() {
            return Err(FsBridgeError::Invalid);
        }
        let nonblock = ((resolved.flags | entry.flags) & O_NONBLOCK) != 0;
        loop {
            let gen = io_wait_gen();
            match read_eventfd_to_user(entry.blob_id, buf_ptr) {
                // Nothing has happened yet: a program that may wait does.
                Err(FsBridgeError::WouldBlock) if !nonblock => wait_for_io_event_of(entry.blob_id, gen)?,
                result => return result,
            };
        }
    }

    if let Some(result) = read_device(entry.blob_id, buf_ptr, count) {
        return result;
    }

    let block = ((resolved.flags | entry.flags) & O_NONBLOCK) == 0;
    if let Some(result) = read_event_fd(entry.blob_id, buf_ptr, count, block, pid) {
        return result;
    }

    if is_pseudo_blob(&entry.blob_id, PSEUDO_SOCKET_TAG) {
        let nonblock = ((resolved.flags | entry.flags) & O_NONBLOCK) != 0;
        return socket_read_to_user(entry.blob_id, buf_ptr, count, true, nonblock);
    }

    if is_pseudo_blob(&entry.blob_id, PSEUDO_NET_SOCKET_TAG) {
        let nonblock = ((resolved.flags | entry.flags) & O_NONBLOCK) != 0;
        let flags = if nonblock { 0x40 } else { 0 };
        return crate::syscall::net_bridge::net_recvfrom_blob(
            entry.blob_id,
            buf_ptr,
            count,
            flags,
            0,
            0,
        )
        .map_err(errno_to_fs_error);
    }

    sync_shared_frames_to_blob(&entry.blob_id)?;
    let start = entry.cursor;
    // The place is taken first: a large read lets the others go on, and two threads never get the same bytes.
    let len = blob_len(&entry.blob_id).map_err(exofs_to_bridge_error)? as u64;
    let end = start.saturating_add((count as u64).min(len.saturating_sub(start)));
    progress::unsure();
    OBJECT_TABLE.set_cursor(obj_fd, end).map_err(exofs_to_bridge_error)?;
    let read = match copy_blob_to_user(&entry.blob_id, start as usize, buf_ptr, count, Some(&|| make_room(0))) {
        Err(FsBridgeError::NotFound) if entry.size == 0 => Ok(0),
        read => read,
    };
    let is_at = start.saturating_add(read.as_ref().map_or(0, |&read| read as u64));
    if is_at != end {
        // The file has changed, or the memory is not that of the program.
        OBJECT_TABLE.move_cursor(obj_fd, end, is_at).map_err(exofs_to_bridge_error)?;
    }
    read.map(|read| read as i64)
}

/// `write(fd, buf, count)` -> bytes written.
#[inline]
pub fn fs_write(fd: u32, buf_ptr: u64, count: usize, pid: u32) -> Result<i64, FsBridgeError> {
    if buf_ptr == 0 {
        return Err(FsBridgeError::Fault);
    }
    if count == 0 {
        return Ok(0);
    }
    let resolved = resolve_fd(pid, fd)?;
    if is_tty_handle(resolved.handle) {
        if !fd_can_write_flags(resolved.flags) {
            return Err(FsBridgeError::BadFd);
        }
        return tty_write_from_user(pid, buf_ptr, count);
    }
    if !is_fs_ready() {
        return Err(FsBridgeError::NotReady);
    }

    let obj_fd = resolved.handle;
    let entry = OBJECT_TABLE.get(obj_fd).map_err(exofs_to_bridge_error)?;
    if let Some((place, is_directory)) = removable::opened(&entry.blob_id) {
        if is_directory {
            return Err(FsBridgeError::IsDir);
        }
        return removable::write(&place, obj_fd, &entry, buf_ptr, count, None);
    }
    if !entry.can_write() {
        return Err(FsBridgeError::PermDenied);
    }
    if entry.is_folder {
        return Err(FsBridgeError::IsDir);
    }

    if let Some(result) = write_device(entry.blob_id, buf_ptr, count) {
        return result;
    }

    if is_pseudo_blob(&entry.blob_id, PSEUDO_PIPE_TAG) {
        let nonblock = ((resolved.flags | entry.flags) & O_NONBLOCK) != 0;
        let input = read_user_bytes(buf_ptr, count)?;
        return write_pipe_bytes(entry.blob_id, &input, nonblock, pid);
    }

    if is_pseudo_blob(&entry.blob_id, PSEUDO_EVENTFD_TAG) {
        if count < size_of::<u64>() {
            return Err(FsBridgeError::Invalid);
        }
        return write_eventfd_from_user(entry.blob_id, buf_ptr);
    }

    if is_pseudo_blob(&entry.blob_id, PSEUDO_SOCKET_TAG) {
        let nonblock = ((resolved.flags | entry.flags) & O_NONBLOCK) != 0;
        let input = read_user_bytes(buf_ptr, count)?;
        return write_unix_socket_bytes(entry.blob_id, &input, 0, nonblock, pid);
    }

    if is_pseudo_blob(&entry.blob_id, PSEUDO_NET_SOCKET_TAG) {
        let nonblock = ((resolved.flags | entry.flags) & O_NONBLOCK) != 0;
        let flags = if nonblock { 0x40 } else { 0 };
        return crate::syscall::net_bridge::net_sendto_blob(
            entry.blob_id,
            buf_ptr,
            count,
            flags,
            0,
            0,
        )
        .map_err(errno_to_fs_error);
    }

    let input = read_user_bytes(buf_ptr, count)?;
    write_file_bytes(obj_fd, &entry, &input)
}

/// Writes into an ordinary file: at the end with `O_APPEND`, at the position of the open file without it.
fn write_file_bytes(obj_fd: u32, entry: &ObjectFdEntry, input: &[u8]) -> Result<i64, FsBridgeError> {
    note_write(entry.blob_id);
    let is_at_end = entry.flags & open_flags::O_APPEND != 0;
    if !is_at_end {
        // The same bytes at the same place, as often as needed, until the place has moved.
        progress::begin();
    }
    let start = if is_at_end {
        blob_load::append(entry.blob_id, input).map_err(exofs_to_bridge_error)?
    } else {
        let start = entry.cursor as usize;
        start.checked_add(input.len()).ok_or(FsBridgeError::NoSpace)?;
        blob_load::write(entry.blob_id, start, input).map_err(exofs_to_bridge_error)?;
        start
    };
    let end = start.saturating_add(input.len());
    sync_blob_write_to_shared_frames(&entry.blob_id, start, input);
    OBJECT_TABLE
        .set_cursor(obj_fd, end as u64)
        .map_err(exofs_to_bridge_error)?;
    progress::moved(input.len());
    OBJECT_TABLE
        .set_size(obj_fd, end as u64)
        .map_err(exofs_to_bridge_error)?;
    Ok(input.len() as i64)
}

/// The open file, if it is an ordinary file of ExoFS that is written at its end.
fn appending(fd: u32, pid: u32) -> Option<(u32, ObjectFdEntry)> {
    let resolved = resolve_fd(pid, fd).ok().filter(|resolved| !is_tty_handle(resolved.handle))?;
    let entry = OBJECT_TABLE.get(resolved.handle).ok()?;
    let is_appending = entry.flags & open_flags::O_APPEND != 0
        && entry.can_write()
        && !entry.is_folder
        && KernelFdKind::classify(entry.blob_id).is_exofs_storage()
        && removable::opened(&entry.blob_id).is_none();
    is_appending.then_some((resolved.handle, entry))
}

/// `pread64(fd, buf, count, offset)` without moving the shared file cursor.
#[inline]
pub fn fs_pread64(
    fd: u32,
    buf_ptr: u64,
    count: usize,
    offset: u64,
    pid: u32,
) -> Result<i64, FsBridgeError> {
    if !is_fs_ready() {
        return Err(FsBridgeError::NotReady);
    }
    let _ = pid;
    let obj_fd = resolve_fd(pid, fd)?.handle;
    let entry = OBJECT_TABLE.get(obj_fd).map_err(exofs_to_bridge_error)?;
    if let Some((place, is_directory)) = removable::opened(&entry.blob_id) {
        if is_directory {
            return Err(FsBridgeError::IsDir);
        }
        return removable::read(&place, obj_fd, &entry, buf_ptr, count, Some(offset));
    }
    if !entry.can_read() {
        return Err(FsBridgeError::PermDenied);
    }
    if entry.is_folder {
        return Err(FsBridgeError::IsDir);
    }
    read_blob_at(entry.blob_id, offset, buf_ptr, count)
}

/// `pwrite64(fd, buf, count, offset)` without moving the shared file cursor.
#[inline]
pub fn fs_pwrite64(
    fd: u32,
    buf_ptr: u64,
    count: usize,
    offset: u64,
    pid: u32,
) -> Result<i64, FsBridgeError> {
    if !is_fs_ready() {
        return Err(FsBridgeError::NotReady);
    }
    let _ = pid;
    let obj_fd = resolve_fd(pid, fd)?.handle;
    let entry = OBJECT_TABLE.get(obj_fd).map_err(exofs_to_bridge_error)?;
    if let Some((place, is_directory)) = removable::opened(&entry.blob_id) {
        if is_directory {
            return Err(FsBridgeError::IsDir);
        }
        return removable::write(&place, obj_fd, &entry, buf_ptr, count, Some(offset));
    }
    if !entry.can_write() {
        return Err(FsBridgeError::PermDenied);
    }
    if entry.is_folder {
        return Err(FsBridgeError::IsDir);
    }
    let written = write_blob_at(entry.blob_id, offset, buf_ptr, count)?;
    let new_size = offset.saturating_add(written as u64).max(entry.size);
    OBJECT_TABLE
        .set_size(obj_fd, new_size)
        .map_err(exofs_to_bridge_error)?;
    Ok(written)
}

/// `readv(fd, iov, iovcnt)`.
#[inline]
pub fn fs_readv(fd: u32, iov_ptr: u64, iovcnt: u32, pid: u32) -> Result<i64, FsBridgeError> {
    if let Some(result) = crate::syscall::net_bridge::net_vectored(fd, iov_ptr, iovcnt, pid, false) {
        return result.map_err(errno_to_fs_error);
    }
    vectored_io(iov_ptr, iovcnt, |base, len| fs_read(fd, base, len, pid))
}

/// `writev(fd, iov, iovcnt)`.
#[inline]
pub fn fs_writev(fd: u32, iov_ptr: u64, iovcnt: u32, pid: u32) -> Result<i64, FsBridgeError> {
    if let Some(result) = crate::syscall::net_bridge::net_vectored(fd, iov_ptr, iovcnt, pid, true) {
        return result.map_err(errno_to_fs_error);
    }
    if let Some((obj_fd, entry)) = appending(fd, pid) {
        // In one piece: the pieces of another program do not come between these.
        let mut all = Vec::new();
        vectored_io(iov_ptr, iovcnt, |base, len| {
            let piece = read_user_bytes(base, len)?;
            all.try_reserve(piece.len()).map_err(|_| FsBridgeError::NoMemory)?;
            all.extend_from_slice(&piece);
            Ok(len as i64)
        })?;
        return if all.is_empty() { Ok(0) } else { write_file_bytes(obj_fd, &entry, &all) };
    }
    vectored_io(iov_ptr, iovcnt, |base, len| fs_write(fd, base, len, pid))
}

/// `preadv(fd, iov, iovcnt, offset)`.
#[inline]
pub fn fs_preadv(
    fd: u32,
    iov_ptr: u64,
    iovcnt: u32,
    offset: u64,
    pid: u32,
) -> Result<i64, FsBridgeError> {
    let mut pos = offset;
    vectored_io(iov_ptr, iovcnt, |base, len| {
        let n = fs_pread64(fd, base, len, pos, pid)?;
        pos = pos.saturating_add(n as u64);
        Ok(n)
    })
}

/// `pwritev(fd, iov, iovcnt, offset)`.
#[inline]
pub fn fs_pwritev(
    fd: u32,
    iov_ptr: u64,
    iovcnt: u32,
    offset: u64,
    pid: u32,
) -> Result<i64, FsBridgeError> {
    let mut pos = offset;
    vectored_io(iov_ptr, iovcnt, |base, len| {
        let n = fs_pwrite64(fd, base, len, pos, pid)?;
        pos = pos.saturating_add(n as u64);
        Ok(n)
    })
}

/// `lseek(fd, offset, whence)` -> new position.
#[inline]
pub fn fs_lseek(fd: u32, offset: i64, whence: u32, pid: u32) -> Result<i64, FsBridgeError> {
    if !is_fs_ready() {
        return Err(FsBridgeError::NotReady);
    }
    let obj_fd = resolve_fd(pid, fd)?.handle;
    let entry = OBJECT_TABLE.get(obj_fd).map_err(exofs_to_bridge_error)?;
    if is_pseudo_blob(&entry.blob_id, PSEUDO_PIPE_TAG)
        || is_pseudo_blob(&entry.blob_id, PSEUDO_SOCKET_TAG)
        || is_pseudo_blob(&entry.blob_id, PSEUDO_NET_SOCKET_TAG)
        || is_pseudo_blob(&entry.blob_id, PSEUDO_EVENTFD_TAG)
        || matches!(KernelFdKind::classify(entry.blob_id), KernelFdKind::Event(_))
    {
        return Err(FsBridgeError::IllegalSeek);
    }
    let base = match whence {
        SEEK_SET => 0i64,
        SEEK_CUR => entry.cursor as i64,
        SEEK_END => match removable::stat_opened(&entry.blob_id) {
            Some(stat) => stat?.st_size,
            None => blob_len(&entry.blob_id).map_err(exofs_to_bridge_error)? as i64,
        },
        _ => return Err(FsBridgeError::Invalid),
    };
    let new_pos = base.checked_add(offset).ok_or(FsBridgeError::Invalid)?;
    if new_pos < 0 {
        return Err(FsBridgeError::Invalid);
    }
    OBJECT_TABLE
        .set_cursor(obj_fd, new_pos as u64)
        .map_err(exofs_to_bridge_error)?;
    crate::syscall::progress::gives(new_pos as u64);
    Ok(new_pos)
}
