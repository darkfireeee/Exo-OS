//! blob_names.rs — Which blobs are still reachable through a name?
//!
//! A file may have several names (hard links) and nothing on disk counts them. Before
//! the blocks of a removed file are given back, every directory is searched: a blob is
//! freed only when no directory names it any more. If one directory cannot be read, a
//! name may be hiding in it, so nothing is freed.

use alloc::collections::BTreeSet;
use alloc::vec::Vec;

use crate::fs::exofs::cache::blob_cache::BLOB_CACHE;
use crate::fs::exofs::core::types::object_id_from_blob_id;
use crate::fs::exofs::core::{BlobId, ExofsError, ExofsResult};
use crate::fs::exofs::path::path_index::for_each_raw_entry;
use crate::scheduler::sync::spinlock::SpinLock;

use super::object_store;
use super::task_lock::{TaskLock, TaskLockGuard};

/// Kind of a directory entry that names a directory.
const KIND_DIRECTORY: u8 = 0;

/// Held by every operation that gives, moves, or removes a name.
///
/// Changing a directory means reading its list, changing it, and storing the result:
/// two programs doing so at the same time would erase each other's work. Order: this
/// lock, then `OBJECT_LIFECYCLE_LOCK`. Saves do not need it, they work on frozen lists.
static NAMES_LOCK: TaskLock = TaskLock::new();

pub(crate) fn lock_names() -> TaskLockGuard<'static> {
    NAMES_LOCK.lock()
}

/// Same, for callers that must not wait.
pub(crate) fn try_lock_names() -> Option<TaskLockGuard<'static>> {
    NAMES_LOCK.try_lock()
}

/// Blobs that lost a name and may have to be removed from the disk (RAM only: the
/// names themselves are saved in the same step as the removal).
static PENDING_REMOVALS: SpinLock<Vec<BlobId>> = SpinLock::new(Vec::new());

/// Asks the next save to free `blob` if nothing names it any more.
pub(crate) fn request_removal(blob: BlobId) {
    let mut pending = PENDING_REMOVALS.lock();
    // Out of memory: the blob stays on disk without a name, no content is at risk.
    if pending.try_reserve(1).is_ok() {
        pending.push(blob);
    }
}

/// Takes the list of requested removals, without duplicates.
pub(crate) fn take_requested_removals() -> Vec<BlobId> {
    let mut list = core::mem::take(&mut *PENDING_REMOVALS.lock());
    list.sort_unstable();
    list.dedup();
    list
}

#[cfg(test)]
pub(crate) fn reset_requested_removals() {
    PENDING_REMOVALS.lock().clear();
}

/// Root directory of the tree.
pub(crate) fn root_directory() -> BlobId {
    BlobId::from_bytes_blake3(b"/")
}

/// List of a directory as it is now, saved or not, for `without_name`.
pub(crate) fn current_list(directory: &BlobId) -> ExofsResult<Option<Vec<u8>>> {
    match BLOB_CACHE.snapshot(directory)? {
        Some(list) => list.to_vec().map(Some),
        None => object_store::load_blob_data_if_available(directory),
    }
}

/// Returns those of `blobs` that no directory names.
///
/// `load` returns the content of a directory list; it defines the state being
/// examined. Fails if any directory reachable from the root cannot be read.
pub(crate) fn without_name(
    blobs: &[BlobId],
    mut load: impl FnMut(&BlobId) -> ExofsResult<Option<Vec<u8>>>,
) -> ExofsResult<Vec<BlobId>> {
    // The native calls store a transformed identifier in the entries.
    let mut wanted: BTreeSet<[u8; 32]> = BTreeSet::new();
    for blob in blobs {
        wanted.insert(blob.0);
        wanted.insert(object_id_from_blob_id(blob).0);
    }
    let mut named: BTreeSet<[u8; 32]> = BTreeSet::new();
    let mut seen: BTreeSet<[u8; 32]> = BTreeSet::new();
    let mut todo: Vec<[u8; 32]> = Vec::new();
    let mut next = Some(root_directory().0);
    while let Some(id) = next.take().or_else(|| todo.pop()) {
        if !seen.insert(id) {
            continue;
        }
        let list = match load(&BlobId(id))? {
            Some(list) => list,
            None => {
                let native = BlobId(object_id_from_blob_id(&BlobId(id)).0);
                load(&native)?.ok_or(ExofsError::ObjectNotFound)?
            }
        };
        let mut out_of_memory = false;
        for_each_raw_entry(&list, |object, kind| {
            if wanted.contains(&object.0) {
                named.insert(object.0);
            }
            if kind == KIND_DIRECTORY {
                match todo.try_reserve(1) {
                    Ok(()) => todo.push(object.0),
                    Err(_) => out_of_memory = true,
                }
            }
        })?;
        if out_of_memory {
            return Err(ExofsError::NoMemory);
        }
        crate::scheduler::core::switch::maybe_yield_kthread();
    }
    let mut out = Vec::new();
    out.try_reserve_exact(blobs.len())
        .map_err(|_| ExofsError::NoMemory)?;
    out.extend(
        blobs
            .iter()
            .filter(|b| !named.contains(&b.0) && !named.contains(&object_id_from_blob_id(b).0)),
    );
    Ok(out)
}
