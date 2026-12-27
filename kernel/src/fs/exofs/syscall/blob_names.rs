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
use crate::fs::exofs::path::path_index::for_each_raw_name;
use crate::scheduler::sync::spinlock::SpinLock;

use super::object_fd::OBJECT_TABLE;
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
    WAITING_REMOVALS.lock().clear();
}

/// Removals that must wait, as last written in `waiting_list_blob`.
static WAITING_REMOVALS: SpinLock<Vec<BlobId>> = SpinLock::new(Vec::new());

/// System blob holding the removals that must wait: without it, their blocks would be
/// lost for good if the system stopped before the file is closed.
fn waiting_list_blob() -> BlobId {
    // Not a path: no file can have this identifier.
    BlobId::from_bytes_blake3(b"exofs:waiting-removals")
}

/// True for the blob that holds this list.
pub(crate) fn is_record(blob: &BlobId) -> bool {
    *blob == waiting_list_blob()
}

/// True if the content of a removed file is still needed: it is open, or it is a program that runs.
pub(crate) fn is_in_use(blob: &BlobId) -> bool {
    OBJECT_TABLE.open_count_for(blob) != 0
        || crate::fs::elf_loader_impl::cache::is_running(blob)
}

/// Called by a save before it freezes the content: records those of `requested` that
/// must wait, so that they are saved together with the removal of their names.
///
/// If memory or room in the cache is missing, the record stays as it was and the next
/// save tries again: only space is at stake, and the save itself must go on.
pub(crate) fn remember_waiting(requested: &mut Vec<BlobId>) {
    let count = requested.iter().filter(|b| is_in_use(b)).count();
    let mut waiting = Vec::new();
    let mut content = Vec::new();
    let room = waiting.try_reserve(count).is_ok()
        && content.try_reserve(count * 32).is_ok()
        && requested.try_reserve(1).is_ok();
    if !room {
        return;
    }
    // `take`: a file may be opened by its descriptor meanwhile, the room is limited.
    waiting.extend(requested.iter().copied().filter(is_in_use).take(count));
    if waiting == *WAITING_REMOVALS.lock() {
        return;
    }
    let list = waiting_list_blob();
    if waiting.is_empty() {
        requested.push(list);
        requested.sort_unstable();
        BLOB_CACHE.invalidate(&list);
    } else {
        waiting.iter().for_each(|blob| content.extend_from_slice(&blob.0));
        if BLOB_CACHE.insert_dirty(list, content).is_err() {
            return;
        }
    }
    *WAITING_REMOVALS.lock() = waiting;
}

/// Called at boot: nothing is open any more, so what was waiting can be removed. The
/// next save still checks the names of each blob before freeing it.
pub(crate) fn restore_waiting() -> ExofsResult<()> {
    let list = waiting_list_blob();
    let Some(content) = object_store::load_blob_data_if_available(&list)? else {
        return Ok(());
    };
    let mut waiting = Vec::new();
    waiting
        .try_reserve_exact(content.len() / 32)
        .map_err(|_| ExofsError::NoMemory)?;
    for id in content.chunks_exact(32) {
        let mut blob = [0u8; 32];
        blob.copy_from_slice(id);
        waiting.push(BlobId(blob));
        request_removal(BlobId(blob));
    }
    *WAITING_REMOVALS.lock() = waiting;
    Ok(())
}

/// Root directory of the tree: the number of the path `/`.
pub(crate) const ROOT: BlobId = BlobId([
    0x32, 0x9F, 0x85, 0xAC, 0x6E, 0x63, 0x10, 0xF8, 0xFC, 0x81, 0x48, 0xA4, 0x83, 0x07, 0x00, 0x2A, 0xD1, 0xAB, 0x5C, 0x49, 0x3A, 0x81, 0x5F, 0xD6,
    0x11, 0x6B, 0x2A, 0x52, 0xAD, 0xD8, 0x07, 0xD9,
]);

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
    for_each_name(&mut load, |object| {
        if wanted.contains(object) {
            named.insert(*object);
        }
    })?;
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

/// True if more than one name leads to `blob`. Fails like `without_name`.
pub(crate) fn has_several_names(blob: &BlobId) -> ExofsResult<bool> {
    let native = object_id_from_blob_id(blob).0;
    let mut names = 0usize;
    for_each_name(current_list, |object| {
        if *object == blob.0 || *object == native {
            names += 1;
        }
    })?;
    Ok(names > 1)
}

/// Calls `visit` with the identifier found under every name of the tree.
fn for_each_name(
    mut load: impl FnMut(&BlobId) -> ExofsResult<Option<Vec<u8>>>,
    mut visit: impl FnMut(&[u8; 32]),
) -> ExofsResult<()> {
    let mut seen: BTreeSet<[u8; 32]> = BTreeSet::new();
    let mut todo: Vec<[u8; 32]> = Vec::new();
    let mut next = Some(ROOT.0);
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
        for_each_raw_name(&list, |_, object, kind| {
            visit(&object.0);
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
    Ok(())
}
