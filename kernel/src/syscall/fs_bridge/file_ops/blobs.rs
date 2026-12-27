//! The content behind a file: its size, its bytes, and how it grows.

use alloc::collections::BTreeMap;
use alloc::vec::Vec;
use core::mem::size_of;
use spin::Mutex;

use crate::fs::exofs::cache::BLOB_CACHE;
use crate::fs::exofs::core::{BlobId, ExofsError};
use crate::fs::exofs::syscall::object_fd::{open_flags, OBJECT_TABLE};
use crate::fs::exofs::syscall::{blob_load, blob_names, object_store};
use crate::scheduler::core::switch::make_room;
use crate::syscall::validation::{copy_from_user, copy_to_user, read_user_typed, write_user_typed};
use super::super::{
    BLOB_EXEC_TRUSTED_SYSTEM, BLOB_EXEC_WRITTEN_RUNTIME, F_SEAL_GROW, F_SEAL_SHRINK, F_SEAL_WRITE,
    FsBridgeError, KernelFdKind, PSEUDO_MEMFD_TAG, exofs_to_bridge_error,
    get_memfd_seals, is_pseudo_blob, note_write, read_user_bytes, update_blob_exec_policy,
};
use super::shared::{
    SHARED_BLOB_FRAMES, cut_shared_frames, page_address, sync_blob_write_to_shared_frames,
    sync_shared_frames_to_blob,
};

#[inline]
pub fn blob_len(blob_id: &BlobId) -> crate::fs::exofs::core::ExofsResult<usize> {
    if let Some(len) = BLOB_CACHE.len(blob_id) {
        return Ok(len);
    }
    Ok(object_store::persisted_size(blob_id)?.map_or(0, |len| len as usize))
}

#[inline]
pub fn ensure_blob_exists(blob_id: BlobId) -> Result<(), FsBridgeError> {
    blob_load::load_or_create(blob_id).map_err(exofs_to_bridge_error)
}

/// `ESPIPE` for a pipe, a socket, an `eventfd`…: what the kernel keeps for them must not be read or written as a file.
pub(super) fn refuse_stream(blob_id: &BlobId) -> Result<(), FsBridgeError> {
    if KernelFdKind::classify(*blob_id).is_stream() { Err(FsBridgeError::IllegalSeek) } else { Ok(()) }
}

#[inline]
pub fn snapshot_blob(blob_id: &BlobId) -> Result<Vec<u8>, FsBridgeError> {
    blob_load::content(blob_id)
        .map_err(exofs_to_bridge_error)?
        .map(|data| data.to_vec())
        .ok_or(FsBridgeError::NotFound)
}

#[inline]
pub fn resize_regular_blob(blob_id: BlobId, length: u64) -> Result<(), FsBridgeError> {
    refuse_stream(&blob_id)?;
    if length > i64::MAX as u64 || length > usize::MAX as u64 {
        return Err(FsBridgeError::Invalid);
    }

    ensure_blob_exists(blob_id)?;
    // S5A: Enforce `memfd` seals (`F_SEAL_SHRINK`, `F_SEAL_GROW`, `F_SEAL_WRITE`) and
    // structurally block shrinking a `memfd` that is currently `MAP_SHARED` by another
    // process (prevents SIGBUS DoS against `fb_server` / `exo_compositor`).
    if is_pseudo_blob(&blob_id, PSEUDO_MEMFD_TAG) {
        let cur_len = blob_len(&blob_id).map_err(exofs_to_bridge_error)? as u64;
        let seals = get_memfd_seals(&blob_id);
        if (seals & F_SEAL_WRITE) != 0 && length != cur_len {
            return Err(FsBridgeError::OpNotPermitted);
        }
        if length < cur_len {
            if (seals & F_SEAL_SHRINK) != 0 {
                return Err(FsBridgeError::OpNotPermitted);
            }
            let caller_pid = crate::syscall::fast_path::syscall_current_pid();
            let shared_by_other = SHARED_BLOB_FRAMES.lock().of(&blob_id).any(|p| {
                p.multi_mapped || (p.first_mapper_pid != 0 && p.first_mapper_pid != caller_pid)
            });
            if shared_by_other {
                return Err(FsBridgeError::OpNotPermitted);
            }
        }
        if length > cur_len && (seals & F_SEAL_GROW) != 0 {
            return Err(FsBridgeError::OpNotPermitted);
        }
    }

    blob_load::set_size(blob_id, length as usize).map_err(exofs_to_bridge_error)?;
    cut_shared_frames(&blob_id, length as usize);
    Ok(())
}

/// A small part of a file with what programs have changed in it through their memory, that is not in the file yet.
pub fn read_with_memory(blob_id: &BlobId, offset: usize, count: usize) -> Result<Vec<u8>, FsBridgeError> {
    let mut bytes = blob_load::read_at(blob_id, offset, count).map_err(exofs_to_bridge_error)?;
    let first = (offset / 4096) as u64;
    let last = (offset.saturating_add(count) / 4096) as u64;
    for (_, page) in SHARED_BLOB_FRAMES.lock().0.range((*blob_id, first)..=(*blob_id, last)) {
        let start = (page.page_idx as usize).saturating_mul(4096);
        let (from, to) = (start.max(offset), (start.saturating_add(4096)).min(offset + bytes.len()));
        if from < to {
            // SAFETY: a pinned 4 KiB physical frame, mapped in the kernel physmap; the copy stays inside of it.
            let changed = unsafe { core::slice::from_raw_parts(page_address(page.frame).add(from - start), to - from) };
            bytes[from - offset..to - offset].copy_from_slice(changed);
        }
    }
    Ok(bytes)
}

/// Copies up to `count` bytes of a blob to a program, in steps: a large read does not need
/// one buffer of the same size. Returns the length copied, less than `count` at the end of
/// the blob. Calls `pause` between two steps: the file may change meanwhile.
pub(crate) fn copy_blob_to_user(
    blob_id: &BlobId,
    offset: usize,
    dst: u64,
    count: usize,
    pause: &dyn Fn(),
) -> Result<usize, FsBridgeError> {
    const STEP: usize = 1024 * 1024;
    // `read_at` says it if there is none.
    let _is_there = blob_load::load_with_pauses(blob_id, pause).map_err(exofs_to_bridge_error)?;
    let mut done = 0usize;
    while done < count {
        let at = offset.checked_add(done).ok_or(FsBridgeError::Invalid)?;
        let step = (count - done).min(STEP);
        let data = blob_load::read_at(blob_id, at, step).map_err(exofs_to_bridge_error)?;
        if !data.is_empty() {
            copy_to_user((dst + done as u64) as *mut u8, data.as_ptr(), data.len())
                .map_err(|_| FsBridgeError::Fault)?;
        }
        done += data.len();
        if data.len() < step {
            break;
        }
        pause();
    }
    Ok(done)
}

#[inline]
pub fn read_blob_at(
    blob_id: BlobId,
    offset: u64,
    buf_ptr: u64,
    count: usize,
) -> Result<i64, FsBridgeError> {
    refuse_stream(&blob_id)?;
    if buf_ptr == 0 && count != 0 {
        return Err(FsBridgeError::Fault);
    }
    if count == 0 {
        return Ok(0);
    }

    if offset > usize::MAX as u64 {
        return Err(FsBridgeError::Invalid);
    }

    sync_shared_frames_to_blob(&blob_id)?;
    copy_blob_to_user(&blob_id, offset as usize, buf_ptr, count, &|| make_room(0)).map(|n| n as i64)
}

#[inline]
pub fn write_blob_at(
    blob_id: BlobId,
    offset: u64,
    buf_ptr: u64,
    count: usize,
) -> Result<i64, FsBridgeError> {
    refuse_stream(&blob_id)?;
    if buf_ptr == 0 && count != 0 {
        return Err(FsBridgeError::Fault);
    }
    if count == 0 {
        return Ok(0);
    }
    if offset > usize::MAX as u64 {
        return Err(FsBridgeError::Invalid);
    }

    let input = read_user_bytes(buf_ptr, count)?;

    if is_pseudo_blob(&blob_id, PSEUDO_MEMFD_TAG) && (get_memfd_seals(&blob_id) & F_SEAL_WRITE) != 0
    {
        return Err(FsBridgeError::OpNotPermitted);
    }
    update_blob_exec_policy(blob_id, BLOB_EXEC_WRITTEN_RUNTIME, BLOB_EXEC_TRUSTED_SYSTEM);
    note_write(blob_id);

    let start = offset as usize;
    blob_load::write(blob_id, start, &input).map_err(exofs_to_bridge_error)?;
    sync_blob_write_to_shared_frames(&blob_id, start, &input);
    Ok(count as i64)
}

#[inline]
pub fn read_blob_bytes_at(
    blob_id: BlobId,
    offset: u64,
    count: usize,
) -> Result<Vec<u8>, FsBridgeError> {
    refuse_stream(&blob_id)?;
    if count == 0 {
        return Ok(Vec::new());
    }
    if offset > usize::MAX as u64 {
        return Err(FsBridgeError::Invalid);
    }
    sync_shared_frames_to_blob(&blob_id)?;
    blob_load::read_at(&blob_id, offset as usize, count).map_err(exofs_to_bridge_error)
}

#[inline]
pub fn write_blob_bytes_at(blob_id: BlobId, offset: u64, bytes: &[u8]) -> Result<i64, FsBridgeError> {
    refuse_stream(&blob_id)?;
    if bytes.is_empty() {
        return Ok(0);
    }
    if offset > usize::MAX as u64 {
        return Err(FsBridgeError::Invalid);
    }
    if is_pseudo_blob(&blob_id, PSEUDO_MEMFD_TAG) && (get_memfd_seals(&blob_id) & F_SEAL_WRITE) != 0
    {
        return Err(FsBridgeError::OpNotPermitted);
    }
    update_blob_exec_policy(blob_id, BLOB_EXEC_WRITTEN_RUNTIME, BLOB_EXEC_TRUSTED_SYSTEM);
    note_write(blob_id);

    let start = offset as usize;
    blob_load::write(blob_id, start, bytes).map_err(exofs_to_bridge_error)?;
    sync_blob_write_to_shared_frames(&blob_id, start, bytes);
    Ok(bytes.len() as i64)
}
