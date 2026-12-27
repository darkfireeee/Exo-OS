//! Files without a name that a program still has open.

use alloc::vec::Vec;
use core::mem::size_of;
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use spin::Mutex;

use crate::security::capability::files;
use crate::fs::exofs::cache::BLOB_CACHE;
use crate::fs::exofs::core::{BlobId, ExofsError, ObjectId};
use crate::fs::exofs::syscall::object_fd::OBJECT_TABLE;
use crate::ipc::core::types::IpcError;
use crate::syscall::validation::{copy_from_user, read_user_typed};
use super::errors::FsBridgeError;

/// Blobs unlinked/overwritten while still referenced by open file descriptors
/// (POSIX deferred unlink): cleaned up once `OBJECT_TABLE.open_count_for(&blob_id) == 0`.
/// S4 Ring 0 DoS confinement: bounded globally and per PID with explicit `try_reserve`.
pub const MAX_DEFERRED_UNLINKS_PER_PID: usize = 256;
pub const MAX_DEFERRED_UNLINKS_GLOBAL: usize = 4096;

pub static DEFERRED_UNLINK_BLOBS: Mutex<Vec<(BlobId, u32)>> = Mutex::new(Vec::new());
pub static NEXT_UNLINK_GEN: AtomicU64 = AtomicU64::new(1);

pub fn mark_deferred_unlink_for_pid(
    blob_id: BlobId,
    pid: u32,
) -> Result<(), FsBridgeError> {
    let mut list = DEFERRED_UNLINK_BLOBS.lock();
    if list.iter().any(|(b, _)| *b == blob_id) {
        return Ok(());
    }
    if !crate::security::may_take_a_place(list.len(), MAX_DEFERRED_UNLINKS_GLOBAL, pid) {
        return Err(FsBridgeError::NoSpace);
    }
    if pid != 0 {
        let per_pid = list.iter().filter(|(_, owner)| *owner == pid).count();
        if per_pid >= MAX_DEFERRED_UNLINKS_PER_PID {
            return Err(FsBridgeError::NoSpace);
        }
    }
    list.try_reserve(1).map_err(|_| FsBridgeError::NoMemory)?;
    list.push((blob_id, pid));
    Ok(())
}

pub fn is_deferred_unlink(blob_id: &BlobId) -> bool {
    DEFERRED_UNLINK_BLOBS.lock().iter().any(|(b, _)| b == blob_id)
}

/// True if the name of this content was removed while it was open: the one who asks forgets it.
pub fn take_deferred_unlink(blob_id: &BlobId) -> bool {
    let mut list = DEFERRED_UNLINK_BLOBS.lock();
    let Some(pos) = list.iter().position(|(b, _)| b == blob_id) else { return false };
    list.swap_remove(pos);
    true
}
