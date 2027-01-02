//! # syscall/together/files.rs — Files that are in memory, pipes and local sockets
//!
//! What this touches, and what protects it:
//!
//! - the descriptors of the program, the opened files, the queues of pipes and sockets, the cache: a lock each. Nobody
//!   removes a file or saves it meanwhile, nor closes one that can be written: this is done alone;
//! - the place in an opened file, that two threads may move at the same time: [`PLACES`]. Whoever closes the file has it
//!   too: nobody moves the place of another file, that has been opened since under the same number;
//! - the content of the cache is never changed in place: what is being read stays as it was;
//! - the threads that wait: `scheduler/timer/sleep.rs` wakes them one by one.

use crate::arch::x86_64::smp::kernel_lock::{self, shares_now};
use crate::fs::exofs::cache::BLOB_CACHE;
use crate::fs::exofs::core::BlobId;
use crate::fs::exofs::syscall::object_fd::{open_flags, ObjectFdEntry, OBJECT_TABLE};
use crate::fs::exofs::store;
use crate::fs::exofs::syscall::blob_load;
use crate::syscall::progress;
use crate::syscall::fs_bridge as fs;
use crate::syscall::fs_bridge::{FsBridgeError, KernelFdKind};
use crate::syscall::net_bridge::socket_handle_from_raw;
use crate::syscall::numbers::{SYS_NET_READY, SYS_PREAD64, SYS_PWRITE64, SYS_READ};
use super::net;
use spin::Mutex;

/// Larger ones are made alone: the others would wait for them anyway, to get the memory.
const MOST: usize = 1024 * 1024;

/// For `/dev/zero` and the like: nobody waits for long.
const DEVICE: usize = 64 * 1024;

/// Held by whoever reads or writes at the place of an opened file, then moves it. Never while sleeping.
static PLACES: [Mutex<()>; 64] = [const { Mutex::new(()) }; 64];

/// `read`, `write`, `pread64` or `pwrite64`, for a size that is worth it.
pub fn is_ordinary(nr: u64, &[fd, buffer, count, offset, ..]: &[u64; 6]) -> bool {
    buffer != 0 && (1..=MOST as u64).contains(&count) && (!matches!(nr, SYS_PREAD64 | SYS_PWRITE64) || offset <= i64::MAX as u64) && socket_handle_from_raw(fd).is_none()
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

/// True for a file whose content is only in the cache and on the disk. A file that a program has in its own memory needs
/// more care.
fn is_plain(blob: &BlobId) -> bool {
    !fs::SHARED_BLOB_FRAMES.lock().has_any_of(blob)
}

pub fn read(nr: u64, [fd, buffer, count, offset, ..]: [u64; 6]) -> Option<i64> {
    // All that is below tells what it has moved, or says that it does not.
    progress::begin();
    let Opened { handle, entry, is_nonblocking, .. } = opened(fd)?;
    let (blob, count) = (entry.blob_id, count as usize);
    if !entry.can_read() {
        return None;
    }
    match KernelFdKind::classify(blob) {
        KernelFdKind::ExoFsObject(_) if nr == SYS_PREAD64 => read_file(&blob, offset, buffer, count),
        KernelFdKind::ExoFsObject(_) => {
            let _place = lock_place(handle)?;
            // The one of the entry may be out of date.
            let start = OBJECT_TABLE.get(handle).ok()?.cursor;
            let size = read_file(&blob, start, buffer, count)?;
            OBJECT_TABLE.advance_cursor(handle, size as u64).ok()?;
            progress::moved(size as usize);
            Some(size)
        }
        KernelFdKind::Pipe(_) if nr == SYS_READ => answer(fs::read_pipe_to_user(blob, buffer, count, is_nonblocking)),
        KernelFdKind::UnixSocket(_) if nr == SYS_READ && !fs::ways_of(&blob).is_dgram => {
            answer(fs::stream_read_to_user(blob, buffer, count, true, is_nonblocking))
        }
        KernelFdKind::NetSocket(_) if nr == SYS_READ => {
            progress::untold();
            net::read(blob, buffer, count, is_nonblocking)
        }
        // The generator of random numbers has a lock.
        KernelFdKind::Device(_) if nr == SYS_READ && count <= DEVICE => {
            progress::untold();
            answer(fs::read_device(blob, buffer, count)?)
        }
        _ => None,
    }
}

/// The right to move the place of the opened file `handle`, or to close it.
fn lock_place(handle: u32) -> Option<spin::MutexGuard<'static, ()>> {
    loop {
        let place = OBJECT_TABLE.place(handle)?;
        let guard = PLACES[place % PLACES.len()].lock();
        // Whoever had it may have closed the descriptor that kept the place for the others.
        if OBJECT_TABLE.place(handle)? == place {
            return Some(guard);
        }
    }
}

/// True for a file, a folder, a device or a pipe, if to close it only takes it out of tables that have a lock.
fn is_quiet(entry: &ObjectFdEntry) -> bool {
    match KernelFdKind::classify(entry.blob_id) {
        // What a program has written is compared with what was there before. One without a name goes away.
        KernelFdKind::ExoFsObject(_) => entry.was.is_none() && !fs::is_deferred_unlink(&entry.blob_id),
        KernelFdKind::Device(_) | KernelFdKind::Pipe(_) => true,
        _ => false,
    }
}

/// Closes a file of a program that ends. Another one may have the same opened file, and use it now. The caller has no lock:
/// if to close it takes more than that, it goes on alone.
pub fn close_at_the_end(pid: u32, handle: u64) {
    if shares_now() {
        if close_together(pid, handle) {
            return;
        }
        kernel_lock::be_alone();
    }
    fs::close_handle_of(pid, handle);
}

fn close_together(pid: u32, handle: u64) -> bool {
    let Ok(number) = u32::try_from(handle) else { return false };
    if fs::is_tty_handle(number) {
        return true;
    }
    let Some(_place) = lock_place(number) else { return false };
    // As long as a child or a parent has the same opened file, only one more of its descriptors goes.
    let is_light = OBJECT_TABLE.get(number).is_ok_and(|entry| entry.ref_count > 1 || is_quiet(&entry));
    if is_light {
        fs::close_handle_of(pid, handle);
    }
    is_light
}

/// Closes a file that was only read, and that nothing has to be done for: its name was not removed.
pub fn close(fd: u64) -> Option<i64> {
    if socket_handle_from_raw(fd).is_some() {
        return None;
    }
    let Opened { handle, entry, pid, .. } = opened(fd)?;
    if entry.can_write() || !is_quiet(&entry) {
        return None;
    }
    let _place = lock_place(handle)?;
    // Another thread may have closed it meanwhile, and opened something else.
    let is_the_same = opened(fd).is_some_and(|now| now.handle == handle && now.entry.description == entry.description);
    if !is_the_same {
        return None;
    }
    answer(fs::fs_close(u32::try_from(fd).ok()?, pid))
}

fn read_file(blob: &BlobId, start: u64, buffer: u64, count: usize) -> Option<i64> {
    let space = crate::arch::x86_64::together::memory()?;
    let start = usize::try_from(start).ok()?;
    if !is_plain(blob) {
        return None;
    }
    let mut done = 0;
    while done < count {
        // What is not in memory has to be read from the disk: not here.
        let pieces = BLOB_CACHE.pieces(blob, start.checked_add(done)?, count - done).ok()?;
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

pub fn write(nr: u64, [fd, buffer, count, offset, ..]: [u64; 6]) -> Option<i64> {
    // As in `read`.
    progress::begin();
    let Opened { handle, entry, is_nonblocking, pid } = opened(fd)?;
    let (blob, count) = (entry.blob_id, count as usize);
    if !entry.can_write() {
        return None;
    }
    match KernelFdKind::classify(blob) {
        // A folder, that nobody writes in, is not opened to be written.
        KernelFdKind::ExoFsObject(_) if nr == SYS_PWRITE64 => {
            let bytes = fs::read_user_bytes(buffer, count).ok()?;
            let end = write_file(blob, usize::try_from(offset).ok()?, &bytes, false)? as u64;
            OBJECT_TABLE.set_size(handle, end.max(entry.size)).ok()?;
            Some(count as i64)
        }
        _ if nr == SYS_PWRITE64 => None,
        KernelFdKind::ExoFsObject(_) => {
            let bytes = fs::read_user_bytes(buffer, count).ok()?;
            let _place = lock_place(handle)?;
            let is_at_end = entry.flags & open_flags::O_APPEND != 0;
            let start = if is_at_end { BLOB_CACHE.len(&blob)? } else { OBJECT_TABLE.get(handle).ok()?.cursor as usize };
            // At the end of a file, the same bytes would be added twice.
            if is_at_end {
                progress::untold();
            }
            let end = write_file(blob, start, &bytes, is_at_end)? as u64;
            OBJECT_TABLE.set_cursor(handle, end).ok()?;
            progress::moved(count);
            OBJECT_TABLE.set_size(handle, end).ok()?;
            Some(count as i64)
        }
        // Without a reader, the program gets a signal.
        KernelFdKind::Pipe(_) if OBJECT_TABLE.readable_count_for(&blob) != 0 => {
            let bytes = fs::read_user_bytes(buffer, count).ok()?;
            answer(fs::write_pipe_bytes(blob, &bytes, is_nonblocking, pid))
        }
        KernelFdKind::UnixSocket(_) => {
            let now = (fs::io_wait_gen(), fs::ways_of(&blob));
            let peer = fs::socket_peer_blob(blob).ok().filter(|peer| *peer != BlobId([0; 32]))?;
            // As above.
            if count == 0 || now.1.is_dgram || now.1.no_more_out || fs::is_socket_closed(peer) {
                return None;
            }
            let bytes = fs::read_user_bytes(buffer, count).ok()?;
            answer(fs::stream_write(blob, peer, now, &bytes, false, is_nonblocking, pid))
        }
        KernelFdKind::NetSocket(_) => {
            progress::untold();
            net::write(blob, buffer, count, is_nonblocking)
        }
        KernelFdKind::Device(_) => {
            progress::untold();
            answer(fs::write_device(blob, buffer, count)?)
        }
        _ => None,
    }
}

/// Changes a file that is in the cache, and returns where the change ends. `None`, without any change, if the disk has
/// something to say.
fn write_file(blob: BlobId, start: usize, bytes: &[u8], is_at_end: bool) -> Option<usize> {
    let end = start.checked_add(bytes.len())?;
    if !is_plain(&blob) || !store::is_ready() || !blob_load::has_much_room(&blob, start, bytes.len()) {
        return None;
    }
    // Two programs may add to the same file: the second one finds another end.
    BLOB_CACHE.write_at_if(blob, start, bytes, |len| !is_at_end || len == start).ok()??;
    fs::note_write(blob);
    Some(end)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::arch::x86_64::smp::kernel_lock::as_one_that_shares;
    use crate::fs::exofs::core::BlobId;
    use crate::syscall::fs_bridge::special::pseudo_blob::pseudo_blob_id;
    use crate::syscall::fs_bridge::{fs_bridge_init, PSEUDO_PIPE_TAG, PSEUDO_SOCKET_TAG};

    /// How many of four processors had to be alone to close one descriptor each of the same opened file.
    fn alone_among_four(blob: BlobId) -> usize {
        let first = OBJECT_TABLE.open(blob, open_flags::O_RDWR, 0, 0).expect("open");
        let all = [first, OBJECT_TABLE.dup(first).expect("dup"), OBJECT_TABLE.dup(first).expect("dup"), OBJECT_TABLE.dup(first).expect("dup")];
        let ready = std::sync::Barrier::new(all.len());
        let alone = std::thread::scope(|scope| {
            let close = |handle: u32| {
                ready.wait();
                as_one_that_shares(|| {
                    close_at_the_end(0, handle.into());
                    !shares_now()
                })
            };
            all.map(|handle| scope.spawn(move || close(handle))).into_iter().filter_map(|closer| closer.join().ok()).filter(|&was_alone| was_alone).count()
        });
        assert_eq!(OBJECT_TABLE.open_count_for(&blob), 0);
        alone
    }

    /// The last one to close a socket tells its other end, and may have to wait for a server: that one is alone, whoever it is.
    #[test]
    fn only_the_last_one_to_close_a_socket_is_alone() {
        // SAFETY: only says that files can be used.
        unsafe { fs_bridge_init() };
        for turn in 0..200 {
            assert_eq!(alone_among_four(pseudo_blob_id(PSEUDO_SOCKET_TAG, 900_000 + turn)), 1, "turn {turn}");
            assert_eq!(alone_among_four(pseudo_blob_id(PSEUDO_PIPE_TAG, 900_000 + turn)), 0, "turn {turn}");
        }
    }
}
