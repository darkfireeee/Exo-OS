//! # syscall/fs_bridge/special/event_fds.rs — `timerfd`, `signalfd` and `pidfd`
//!
//! Descriptors to wait for a time, a signal or the end of a process with `poll` or `epoll`, like
//! for any other. Their state is the content of their pseudo-blob, as for `eventfd`.

use alloc::vec::Vec;
use spin::Mutex;

use crate::fs::exofs::cache::BLOB_CACHE;
use crate::fs::exofs::core::BlobId;
use crate::fs::exofs::syscall::object_fd::{open_flags, OBJECT_TABLE};
use crate::process::core::pcb::{ProcessControlBlock, ProcessState};
use crate::process::core::{pid::Pid, registry::PROCESS_REGISTRY};
use crate::process::signal::{delivery::NON_BLOCKABLE, wait};
use crate::scheduler::timer::monotonic_ns;
use crate::syscall::fs_bridge::{
    exofs_to_bridge_error, fd_table_flags, install_process_fd, io_wait_gen, is_fs_ready, is_pseudo_blob, is_tty_handle,
    next_pseudo_blob, notify_io_event, resolve_fd, snapshot_blob, wait_for_io_event, FsBridgeError, O_CLOEXEC,
    O_NONBLOCK, PSEUDO_PIDFD_TAG, PSEUDO_SIGNALFD_TAG, PSEUDO_TIMERFD_TAG,
};
use crate::syscall::validation::{copy_to_user, write_user_typed};

/// Several threads may read the same timer: each turn is given to one of them.
static TIMERS: Mutex<()> = Mutex::new(());

fn words<const N: usize>(blob: &BlobId) -> Result<[u64; N], FsBridgeError> {
    let bytes = snapshot_blob(blob)?;
    let mut out = [0; N];
    let mut chunks = bytes.chunks_exact(8);
    for word in &mut out {
        let chunk = chunks.next().ok_or(FsBridgeError::Invalid)?;
        *word = u64::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3], chunk[4], chunk[5], chunk[6], chunk[7]]);
    }
    Ok(out)
}

fn store(blob: BlobId, words: &[u64]) -> Result<(), FsBridgeError> {
    let mut bytes = Vec::new();
    bytes.try_reserve_exact(words.len() * 8).map_err(|_| FsBridgeError::NoMemory)?;
    words.iter().for_each(|word| bytes.extend_from_slice(&word.to_le_bytes()));
    BLOB_CACHE.insert(blob, bytes).map_err(exofs_to_bridge_error)?;
    // Not to be forgotten when memory runs short.
    let _ = BLOB_CACHE.mark_dirty(&blob);
    Ok(())
}

fn open(tag: u8, words: &[u64], flags: u32, pid: u32) -> Result<i64, FsBridgeError> {
    if !is_fs_ready() {
        return Err(FsBridgeError::NotReady);
    }
    if flags & !(O_CLOEXEC | O_NONBLOCK) != 0 {
        return Err(FsBridgeError::Invalid);
    }
    let blob = next_pseudo_blob(tag);
    store(blob, words)?;
    let handle = OBJECT_TABLE
        .open(blob, open_flags::O_RDWR, 0, 0, pid.into())
        .map_err(|e| {
            BLOB_CACHE.invalidate(&blob);
            exofs_to_bridge_error(e)
        })?;
    install_process_fd(pid, handle.into(), fd_table_flags(flags, open_flags::O_RDWR)).map(i64::from).ok_or_else(|| {
        let _ = OBJECT_TABLE.close(handle);
        BLOB_CACHE.invalidate(&blob);
        FsBridgeError::NoMemory
    })
}

/// The pseudo-blob behind a descriptor of this kind.
fn blob_of(fd: u32, tag: u8, pid: u32) -> Result<BlobId, FsBridgeError> {
    let handle = resolve_fd(pid, fd)?.handle;
    if is_tty_handle(handle) {
        return Err(FsBridgeError::Invalid);
    }
    let entry = OBJECT_TABLE.get(handle).map_err(exofs_to_bridge_error)?;
    is_pseudo_blob(&entry.blob_id, tag).then_some(entry.blob_id).ok_or(FsBridgeError::Invalid)
}

fn process(pid: u32) -> Result<&'static ProcessControlBlock, FsBridgeError> {
    PROCESS_REGISTRY.find_by_pid(Pid(pid)).ok_or(FsBridgeError::NoSuchProcess)
}

/// State: next turn on the monotonic clock (0: stopped), interval, and 1 if the times that the
/// program gives are those of the wall clock.
pub fn fs_timerfd_create(flags: u32, realtime: bool, pid: u32) -> Result<i64, FsBridgeError> {
    open(PSEUDO_TIMERFD_TAG, &[0, 0, realtime.into()], flags, pid)
}

pub fn timerfd_is_realtime(fd: u32, pid: u32) -> Result<bool, FsBridgeError> {
    let [_, _, realtime] = words(&blob_of(fd, PSEUDO_TIMERFD_TAG, pid)?)?;
    Ok(realtime != 0)
}

/// What is left before the next turn (0: stopped), and the interval.
pub fn fs_timerfd_gettime(fd: u32, pid: u32) -> Result<(u64, u64), FsBridgeError> {
    let blob = blob_of(fd, PSEUDO_TIMERFD_TAG, pid)?;
    let _guard = TIMERS.lock();
    let [next, interval] = words(&blob)?;
    let now = monotonic_ns();
    let left = match next {
        0 => 0,
        _ if next > now => next - now,
        // Due, and not read yet: the time to the turn after it.
        _ => (now - next).checked_rem(interval).map_or(1, |late| interval - late),
    };
    Ok((left, interval))
}

/// Starts a timer at `next` on the monotonic clock, or stops it with 0. Returns its former state.
pub fn fs_timerfd_settime(fd: u32, next: u64, interval: u64, pid: u32) -> Result<(u64, u64), FsBridgeError> {
    let before = fs_timerfd_gettime(fd, pid)?;
    let blob = blob_of(fd, PSEUDO_TIMERFD_TAG, pid)?;
    {
        let _guard = TIMERS.lock();
        let [_, _, realtime] = words(&blob)?;
        store(blob, &[next, interval, realtime])?;
    }
    notify_io_event(Some(blob));
    Ok(before)
}

/// Turns since the last call, and the state after them.
fn turns(next: u64, interval: u64, now: u64) -> (u64, u64) {
    match (now.checked_sub(next), interval) {
        _ if next == 0 => (0, next),
        (None, _) => (0, next),
        (Some(_), 0) => (1, 0),
        (Some(late), _) => {
            let turns = late / interval + 1;
            (turns, next.saturating_add(turns.saturating_mul(interval)))
        }
    }
}

fn read_timerfd(blob: BlobId, buffer: u64, wait: bool) -> Result<i64, FsBridgeError> {
    loop {
        let seen = io_wait_gen();
        let next = {
            let _guard = TIMERS.lock();
            let [next, interval, realtime] = words(&blob)?;
            let (count, after) = turns(next, interval, monotonic_ns());
            if count != 0 {
                write_user_typed(buffer, count).map_err(|_| FsBridgeError::Fault)?;
                store(blob, &[after, interval, realtime])?;
                return Ok(8);
            }
            next
        };
        if !wait {
            return Err(FsBridgeError::WouldBlock);
        }
        wait_for_io_event(seen, (next != 0).then_some(next), 1_000_000_000)?;
    }
}

/// `signalfd4(fd, mask, flags)`: a new descriptor if `fd` is -1.
pub fn fs_signalfd(fd: i32, mask: u64, flags: u32, pid: u32) -> Result<i64, FsBridgeError> {
    let mask = mask & !NON_BLOCKABLE;
    if fd == -1 {
        return open(PSEUDO_SIGNALFD_TAG, &[mask], flags, pid);
    }
    let blob = blob_of(fd as u32, PSEUDO_SIGNALFD_TAG, pid)?;
    store(blob, &[mask])?;
    notify_io_event(Some(blob));
    Ok(fd.into())
}

fn read_signalfd(blob: BlobId, buffer: u64, count: usize, block: bool, pid: u32) -> Result<i64, FsBridgeError> {
    /// `struct signalfd_siginfo`.
    const RECORD: usize = 128;
    let [mask] = words(&blob)?;
    let process = process(pid)?;
    let mut done = 0usize;
    if count < RECORD {
        return Err(FsBridgeError::Invalid);
    }
    while done + RECORD <= count {
        // Waits for the first one only.
        let deadline = if block && done == 0 { None } else { Some(0) };
        let (signal, info) = match wait::wait_for(process, mask, deadline) {
            Ok(found) => found,
            Err(_) if done != 0 => break,
            Err(wait::WaitEnd::TimedOut) => return Err(FsBridgeError::WouldBlock),
            Err(wait::WaitEnd::Interrupted) => return Err(FsBridgeError::Interrupted),
        };
        let mut record = [0u8; RECORD];
        for (at, word) in [(0, u32::from(signal)), (8, info.code as u32), (12, info.sender_pid), (16, info.sender_uid), (44, info.value_int as u32)] {
            record[at..at + 4].copy_from_slice(&word.to_le_bytes());
        }
        record[48..56].copy_from_slice(&info.value_ptr.to_le_bytes());
        copy_to_user((buffer + done as u64) as *mut u8, record.as_ptr(), RECORD).map_err(|_| FsBridgeError::Fault)?;
        done += RECORD;
    }
    Ok(done as i64)
}

/// `pidfd_open(target)`. The number of a process may be given to another later: the descriptor
/// also remembers which one it was.
pub fn fs_pidfd_open(target: u32, flags: u32, pid: u32) -> Result<i64, FsBridgeError> {
    let process = process(target)?;
    open(PSEUDO_PIDFD_TAG, &[target.into(), identity(process)], flags | O_CLOEXEC, pid)
}

/// Different for two processes that had the same number one after the other.
fn identity(process: &ProcessControlBlock) -> u64 {
    process.unique_id
}

/// The process behind a `pidfd`, `None` if it is gone or has ended.
fn alive(blob: &BlobId) -> Result<Option<u32>, FsBridgeError> {
    let [target, id] = words(blob)?;
    let process = PROCESS_REGISTRY.find_by_pid(Pid(target as u32)).filter(|process| identity(process) == id);
    Ok(process.filter(|p| !matches!(p.state(), ProcessState::Zombie | ProcessState::Dead)).map(|_| target as u32))
}

/// The number of the process behind a `pidfd`.
pub fn fs_pidfd_target(fd: u32, pid: u32) -> Result<u32, FsBridgeError> {
    alive(&blob_of(fd, PSEUDO_PIDFD_TAG, pid)?)?.ok_or(FsBridgeError::NoSuchProcess)
}

/// `read` on one of these descriptors; `None` for any other.
pub fn read_event_fd(blob: BlobId, buffer: u64, count: usize, block: bool, pid: u32) -> Option<Result<i64, FsBridgeError>> {
    if is_pseudo_blob(&blob, PSEUDO_TIMERFD_TAG) {
        return Some(if count < 8 { Err(FsBridgeError::Invalid) } else { read_timerfd(blob, buffer, block) });
    }
    if is_pseudo_blob(&blob, PSEUDO_SIGNALFD_TAG) {
        return Some(read_signalfd(blob, buffer, count, block, pid));
    }
    is_pseudo_blob(&blob, PSEUDO_PIDFD_TAG).then_some(Err(FsBridgeError::Invalid))
}

/// Whether one of these descriptors can be read; `None` for any other.
pub fn event_fd_ready(blob: &BlobId, pid: u32) -> Option<bool> {
    if is_pseudo_blob(blob, PSEUDO_TIMERFD_TAG) {
        return Some(words(blob).is_ok_and(|[next, _]| next != 0 && next <= monotonic_ns()));
    }
    if is_pseudo_blob(blob, PSEUDO_SIGNALFD_TAG) {
        return Some(words(blob).is_ok_and(|[mask]| process(pid).is_ok_and(|p| wait::pending(p) & mask != 0)));
    }
    is_pseudo_blob(blob, PSEUDO_PIDFD_TAG).then(|| matches!(alive(blob), Ok(None)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn turns_of_a_timer_are_counted_once() {
        assert_eq!(turns(0, 5, 100), (0, 0));
        assert_eq!(turns(101, 5, 100), (0, 101));
        assert_eq!(turns(100, 0, 100), (1, 0));
        assert_eq!(turns(100, 10, 100), (1, 110));
        assert_eq!(turns(100, 10, 135), (4, 140));
        let (count, next) = turns(1, 1, u64::MAX);
        assert_eq!((count, next), (u64::MAX, u64::MAX));
    }
}
