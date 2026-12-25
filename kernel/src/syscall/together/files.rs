//! # syscall/together/files.rs — Files that are in memory, pipes and local sockets
//!
//! What this touches, and what protects it:
//!
//! - the descriptors of the program, the opened files, the queues of pipes and sockets, the cache: a lock each. Nobody
//!   closes a file, removes one or saves it meanwhile: this is done alone;
//! - the place in an opened file, that two threads may move at the same time: [`PLACES`];
//! - the content of the cache is never changed in place: what is being read stays as it was;
//! - the threads that wait: `scheduler/timer/sleep.rs` wakes them one by one.

use crate::fs::exofs::cache::BLOB_CACHE;
use crate::fs::exofs::core::BlobId;
use crate::fs::exofs::path::path_index::PATH_INDEX_MAGIC;
use crate::fs::exofs::syscall::object_fd::{open_flags, ObjectFdEntry, OBJECT_TABLE};
use crate::fs::exofs::syscall::{blob_load, object_store};
use crate::syscall::fs_bridge as fs;
use crate::syscall::fs_bridge::{FsBridgeError, KernelFdKind};
use crate::syscall::net_bridge::socket_handle_from_raw;
use crate::syscall::numbers::{SYS_NET_READY, SYS_PREAD64, SYS_READ};
use super::net;
use spin::Mutex;

/// Larger ones are made alone: the others would wait for them anyway, to get the memory.
const MOST: usize = 1024 * 1024;

/// Held by whoever reads or writes at the place of an opened file, then moves it. Never while sleeping.
static PLACES: [Mutex<()>; 64] = [const { Mutex::new(()) }; 64];

/// `read`, `write` or `pread64`, for a size that is worth it.
pub fn is_ordinary(nr: u64, &[fd, buffer, count, offset, ..]: &[u64; 6]) -> bool {
    buffer != 0 && (1..=MOST as u64).contains(&count) && (nr != SYS_PREAD64 || offset <= i64::MAX as u64) && socket_handle_from_raw(fd).is_none()
}

/// `sendto` or `recvfrom` of a size that is worth it, on a network socket.
pub fn is_socket_size(nr: u64, args: &[u64; 6]) -> bool {
    nr == SYS_NET_READY || is_ordinary(nr, args)
}

/// A descriptor of the current program.
struct Opened {
    handle: u32,
    entry: ObjectFdEntry,
    is_nonblocking: bool,
    pid: u32,
}

/// A place of the program that is not there yet, or a wrong one, is looked at alone. Nothing has left the queue of a
/// pipe or socket, or entered it.
fn answer(result: Result<i64, FsBridgeError>) -> Option<i64> {
    (!matches!(result, Err(FsBridgeError::Fault))).then(|| fs::bridge_result(result))
}

fn opened(fd: u64) -> Option<Opened> {
    let pid = crate::arch::x86_64::together::thread()?.pid.0;
    let resolved = fs::resolve_fd(pid, u32::try_from(fd).ok()?).ok()?;
    if !fs::is_fs_ready() || fs::is_tty_handle(resolved.handle) {
        return None;
    }
    let entry = OBJECT_TABLE.get(resolved.handle).ok()?;
    let is_nonblocking = (resolved.flags | entry.flags) & fs::O_NONBLOCK != 0;
    Some(Opened { handle: resolved.handle, entry, is_nonblocking, pid })
}

/// True for a file whose content is only in the cache and on the disk. A directory, or a file that a program has in its
/// own memory, needs more care.
fn is_plain(blob: &BlobId) -> bool {
    let is_directory = BLOB_CACHE.starts_with(blob, &PATH_INDEX_MAGIC.to_le_bytes());
    !is_directory && !fs::SHARED_BLOB_FRAMES.lock().iter().any(|page| page.blob_id == *blob)
}

pub fn read(nr: u64, [fd, buffer, count, offset, ..]: [u64; 6]) -> Option<i64> {
    let Opened { handle, entry, is_nonblocking, .. } = opened(fd)?;
    let (blob, count) = (entry.blob_id, count as usize);
    if !entry.can_read() {
        return None;
    }
    match KernelFdKind::classify(blob) {
        KernelFdKind::ExoFsObject(_) if nr == SYS_PREAD64 => read_file(&blob, offset, buffer, count),
        KernelFdKind::ExoFsObject(_) => {
            let _place = PLACES[OBJECT_TABLE.place(handle)? % PLACES.len()].lock();
            // The one of the entry may be out of date.
            let start = OBJECT_TABLE.get(handle).ok()?.cursor;
            let size = read_file(&blob, start, buffer, count)?;
            OBJECT_TABLE.advance_cursor(handle, size as u64).ok()?;
            Some(size)
        }
        KernelFdKind::Pipe(_) if nr == SYS_READ => answer(fs::read_pipe_to_user(blob, buffer, count, is_nonblocking)),
        KernelFdKind::UnixSocket(_) if nr == SYS_READ && !fs::socket_is_dgram(blob) => {
            answer(fs::socket_read_to_user(blob, buffer, count, true, is_nonblocking))
        }
        KernelFdKind::NetSocket(_) if nr == SYS_READ => net::read(blob, buffer, count, is_nonblocking),
        _ => None,
    }
}

fn read_file(blob: &BlobId, start: u64, buffer: u64, count: usize) -> Option<i64> {
    let space = crate::arch::x86_64::together::memory()?;
    let start = usize::try_from(start).ok()?;
    if !is_plain(blob) {
        return None;
    }
    let mut done = 0;
    while done < count {
        let pieces = BLOB_CACHE.pieces(blob, start.checked_add(done)?, count - done)?;
        let is_stored = pieces.each(|at, bytes| crate::arch::x86_64::together::store(space, buffer + (done + at) as u64, bytes));
        if !is_stored {
            return None;
        }
        done += pieces.len();
        if pieces.len() == 0 {
            break;
        }
    }
    Some(done as i64)
}

pub fn write([fd, buffer, count, ..]: [u64; 6]) -> Option<i64> {
    let Opened { handle, entry, is_nonblocking, pid } = opened(fd)?;
    let (blob, count) = (entry.blob_id, count as usize);
    if !entry.can_write() {
        return None;
    }
    match KernelFdKind::classify(blob) {
        KernelFdKind::ExoFsObject(_) => {
            let bytes = fs::read_user_bytes(buffer, count).ok()?;
            let _place = PLACES[OBJECT_TABLE.place(handle)? % PLACES.len()].lock();
            let is_at_end = entry.flags & open_flags::O_APPEND != 0;
            let start = if is_at_end { BLOB_CACHE.len(&blob)? } else { OBJECT_TABLE.get(handle).ok()?.cursor as usize };
            let end = write_file(blob, start, &bytes, is_at_end)? as u64;
            OBJECT_TABLE.set_cursor(handle, end).ok()?;
            OBJECT_TABLE.set_size(handle, end).ok()?;
            Some(count as i64)
        }
        // Without a reader, the program gets a signal.
        KernelFdKind::Pipe(_) if OBJECT_TABLE.readable_count_for(&blob) != 0 => {
            let bytes = fs::read_user_bytes(buffer, count).ok()?;
            answer(fs::write_pipe_bytes(blob, &bytes, is_nonblocking, pid))
        }
        KernelFdKind::UnixSocket(_) if !fs::socket_is_dgram(blob) => {
            let peer = fs::socket_peer_blob(blob).ok()?;
            // As above.
            if fs::socket_is_write_shutdown(blob) || fs::is_socket_closed(peer) {
                return None;
            }
            let bytes = fs::read_user_bytes(buffer, count).ok()?;
            answer(fs::write_unix_socket_bytes(blob, &bytes, 0, is_nonblocking, pid))
        }
        KernelFdKind::NetSocket(_) => net::write(blob, buffer, count, is_nonblocking),
        _ => None,
    }
}

/// Changes a file that is in the cache, and returns where the change ends. `None`, without any change, if the disk has
/// something to say.
fn write_file(blob: BlobId, start: usize, bytes: &[u8], is_at_end: bool) -> Option<usize> {
    let end = start.checked_add(bytes.len())?;
    let len = BLOB_CACHE.len(&blob)?;
    if !is_plain(&blob) || !object_store::is_ready() || !blob_load::has_much_room(&blob, end.max(len)) {
        return None;
    }
    // Two programs may add to the same file: the second one finds another end.
    BLOB_CACHE.write_at_if(blob, start, bytes, |len| !is_at_end || len == start).ok()??;
    fs::note_write(blob);
    Some(end)
}
