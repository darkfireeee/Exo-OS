//! # syscall/fs_bridge/special/pipe.rs — Anonymous POSIX pipes (`pipe2`, bounded FIFO)

use alloc::vec::Vec;

use crate::fs::exofs::core::BlobId;
use crate::fs::exofs::syscall::object_fd::{open_flags, OBJECT_TABLE};
use crate::syscall::fs_bridge::*;
use crate::syscall::validation::write_user_typed;

use crate::security::shares::account_of_process;

pub const PIPE_MAX_CAPACITY: usize = 65536;

/// The next bytes of a pipe, at most `count`. If `consume`, they leave it.
pub fn read_pipe_payload(blob_id: BlobId, count: usize, consume: bool) -> Result<Vec<u8>, FsBridgeError> {
    let bytes = byte_queue::read_to_vec(&blob_id, count, consume)?;
    if consume && !bytes.is_empty() {
        notify_io_event(Some(blob_id));
    }
    Ok(bytes)
}

/// True if nothing can come any more.
fn has_no_writer(blob_id: &BlobId) -> bool {
    OBJECT_TABLE.open_count_for(blob_id) <= OBJECT_TABLE.readable_count_for(blob_id)
}

/// Read up to `count` bytes from pipe `blob_id` into user `buf_ptr`, consuming only after copy succeeds.
pub fn read_pipe_to_user(
    blob_id: BlobId,
    buf_ptr: u64,
    count: usize,
    nonblock: bool,
) -> Result<i64, FsBridgeError> {
    if count == 0 {
        return Ok(0);
    }
    crate::syscall::progress::begin();
    loop {
        let gen = io_wait_gen();
        let size = byte_queue::read_to_user(&blob_id, buf_ptr, count, true)?;
        if size != 0 {
            notify_io_event(Some(blob_id));
            return Ok(size as i64);
        }
        if has_no_writer(&blob_id) {
            return Ok(0);
        }
        if nonblock {
            return Err(FsBridgeError::WouldBlock);
        }
        let _ = wait_for_io_event_of(blob_id, gen)?;
    }
}

#[inline]
pub fn append_pipe_payload(blob_id: BlobId, bytes: &[u8]) -> Result<i64, FsBridgeError> {
    let written = byte_queue::append(&blob_id, bytes, PIPE_MAX_CAPACITY)?;
    if written > 0 {
        notify_io_event(Some(blob_id));
    }
    Ok(written as i64)
}

/// Write `input` bytes to pipe `blob_id`, checking `SIGPIPE` and `PIPE_MAX_CAPACITY`.
pub fn write_pipe_bytes(
    blob_id: BlobId,
    input: &[u8],
    nonblock: bool,
    pid: u32,
) -> Result<i64, FsBridgeError> {
    crate::syscall::progress::begin();
    loop {
        let gen = io_wait_gen();
        if OBJECT_TABLE.readable_count_for(&blob_id) == 0 {
            let _ = crate::process::signal::delivery::send_signal_to_pid(
                crate::process::core::pid::Pid(pid),
                crate::process::signal::default::Signal::SIGPIPE,
            );
            return Err(FsBridgeError::BrokenPipe);
        }
        if input.is_empty() {
            return Ok(0);
        }
        match append_pipe_payload(blob_id, input) {
            Ok(n) => return Ok(n),
            Err(FsBridgeError::WouldBlock) if !nonblock => {
                let _ = wait_for_io_event_of(blob_id, gen)?;
            }
            Err(e) => return Err(e),
        }
    }
}

/// `pipe2(pipefd, flags)`.
#[inline]
pub fn fs_pipe2(fds_ptr: u64, flags: u32, pid: u32) -> Result<i64, FsBridgeError> {
    if !is_fs_ready() {
        return Err(FsBridgeError::NotReady);
    }
    if fds_ptr == 0 {
        return Err(FsBridgeError::Fault);
    }
    if flags & !(O_CLOEXEC | O_NONBLOCK) != 0 {
        return Err(FsBridgeError::Invalid);
    }

    let blob_id = next_pseudo_blob(PSEUDO_PIPE_TAG);
    byte_queue::connect(&blob_id, BlobId([0; 32]), account_of_process(pid))?;
    open_pipe(blob_id, fds_ptr, flags, pid).inspect_err(|_| cleanup_closed_blob(blob_id))
}

/// Opens both ends of a new pipe. If it fails, no end is left open.
fn open_pipe(blob_id: BlobId, fds_ptr: u64, flags: u32, pid: u32) -> Result<i64, FsBridgeError> {
    let read_fd = OBJECT_TABLE
        .open(blob_id, open_flags::O_RDONLY, 0, 0, pid as u64)
        .map_err(exofs_to_bridge_error)?;
    let write_fd = match OBJECT_TABLE.open(
        blob_id,
        open_flags::O_WRONLY | open_flags::O_APPEND,
        0,
        0,
        pid as u64,
    ) {
        Ok(fd) => fd,
        Err(err) => {
            let _ = OBJECT_TABLE.close(read_fd);
            return Err(exofs_to_bridge_error(err));
        }
    };

    let mut fds = [read_fd as i32, write_fd as i32];
    let has_fd_table = process_has_fd_table(pid);
    if has_fd_table {
        let read_flags = fd_table_flags(flags, open_flags::O_RDONLY);
        let write_flags = fd_table_flags(flags, open_flags::O_WRONLY | open_flags::O_APPEND);
        let Some(read_logical) = install_process_fd(pid, read_fd as u64, read_flags) else {
            let _ = OBJECT_TABLE.close(read_fd);
            let _ = OBJECT_TABLE.close(write_fd);
            return Err(FsBridgeError::NoMemory);
        };
        let Some(write_logical) = install_process_fd(pid, write_fd as u64, write_flags) else {
            let _ = close_process_fd(pid, read_logical as u32);
            let _ = OBJECT_TABLE.close(read_fd);
            let _ = OBJECT_TABLE.close(write_fd);
            return Err(FsBridgeError::NoMemory);
        };
        fds = [read_logical, write_logical];
    }
    if write_user_typed(fds_ptr, fds).is_err() {
        if has_fd_table {
            let _ = close_process_fd(pid, fds[0] as u32);
            let _ = close_process_fd(pid, fds[1] as u32);
        }
        let _ = OBJECT_TABLE.close(read_fd);
        let _ = OBJECT_TABLE.close(write_fd);
        return Err(FsBridgeError::Fault);
    }
    Ok(0)
}
