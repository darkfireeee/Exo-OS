//! blob_names.rs — Which blobs are still reachable through a name?
//!
//! The record of each file says how many names it has (`attributes`). Its blocks are given back once it has none, and nobody
//! uses it. When a part of the disk was lost, the folders are searched instead. If one of them cannot be read, a name may be
//! hiding in it: nothing is freed.

use alloc::collections::BTreeSet;
use alloc::vec::Vec;

use crate::fs::exofs::core::types::object_id_from_blob_id;
use crate::fs::exofs::core::{BlobId, ExofsError, ExofsResult};
use crate::fs::exofs::path::path_index::for_each_raw_name;
use crate::scheduler::sync::spinlock::SpinLock;

use super::object_fd::OBJECT_TABLE;
use super::{attributes, blob_load};
use super::task_lock::{TaskLock, TaskLockGuard};

/// Kind of a directory entry that names a directory.
pub(crate) const KIND_DIRECTORY: u8 = 0;

/// Held by every operation that gives, moves, or removes a name.
///
/// Changing a directory means reading its list, changing it, and storing the result:
/// two programs doing so at the same time would erase each other's work. Order: this
/// lock, then `OBJECT_LIFECYCLE_LOCK`. Saves do not need it, they work on frozen lists.
static NAMES_LOCK: TaskLock = TaskLock::new();

pub(crate) fn lock_names() -> TaskLockGuard<'static> {
    NAMES_LOCK.lock()
}

/// False if an operation on names has fallen asleep in the middle. Who shares the kernel, and has seen that it is not so,
/// needs no lock: those that change names are alone.
pub(crate) fn are_names_still() -> bool {
    !NAMES_LOCK.is_locked()
}

/// Same as [`lock_names`], for callers that must not wait.
pub(crate) fn try_lock_names() -> Option<TaskLockGuard<'static>> {
    NAMES_LOCK.try_lock()
}

/// Blobs that lost a name and may have to be removed from the disk (RAM only: the
/// names themselves are saved in the same step as the removal).
static PENDING_REMOVALS: SpinLock<Removals> = SpinLock::new(Removals { asked: Vec::new(), saving: Vec::new() });

struct Removals {
    asked: Vec<BlobId>,
    /// Those of a save that is not over. They stay here if it fails, or if a fault of the kernel cuts it short.
    saving: Vec<BlobId>,
}

/// Asks the next save to free `blob` if nothing names it any more.
pub(crate) fn request_removal(blob: BlobId) {
    let mut pending = PENDING_REMOVALS.lock();
    // Out of memory: the blob stays on disk without a name, no content is at risk.
    if pending.asked.try_reserve(1).is_ok() {
        pending.asked.push(blob);
    }
}

pub(crate) fn has_requests() -> bool {
    let pending = PENDING_REMOVALS.lock();
    !pending.asked.is_empty() || !pending.saving.is_empty()
}

/// The requested removals, without duplicates. The next save has them as well, until [`removals_are_saved`].
pub(crate) fn take_requested_removals() -> ExofsResult<Vec<BlobId>> {
    let Removals { asked, saving } = &mut *PENDING_REMOVALS.lock();
    saving.try_reserve(asked.len()).map_err(|_| ExofsError::NoMemory)?;
    saving.append(asked);
    saving.sort_unstable();
    saving.dedup();
    let mut list = Vec::new();
    list.try_reserve_exact(saving.len()).map_err(|_| ExofsError::NoMemory)?;
    list.extend_from_slice(saving);
    Ok(list)
}

/// All that [`take_requested_removals`] has given is done, or was asked again.
pub(crate) fn removals_are_saved() {
    PENDING_REMOVALS.lock().saving.clear();
}

#[cfg(test)]
pub(crate) fn reset_requested_removals() {
    let mut pending = PENDING_REMOVALS.lock();
    pending.asked.clear();
    pending.saving.clear();
}

/// True if the content of a removed file is still needed: it is open, or it is a program that runs.
pub(crate) fn is_in_use(blob: &BlobId) -> bool {
    OBJECT_TABLE.open_count_for(blob) != 0
        || crate::fs::elf_loader_impl::cache::is_running(blob)
}

/// Root directory of the tree: the number of the path `/`.
pub(crate) const ROOT: BlobId = BlobId([
    0x32, 0x9F, 0x85, 0xAC, 0x6E, 0x63, 0x10, 0xF8, 0xFC, 0x81, 0x48, 0xA4, 0x83, 0x07, 0x00, 0x2A, 0xD1, 0xAB, 0x5C, 0x49, 0x3A, 0x81, 0x5F, 0xD6,
    0x11, 0x6B, 0x2A, 0x52, 0xAD, 0xD8, 0x07, 0xD9,
]);

/// List of a directory as it is now, saved or not.
pub(crate) fn current_list(directory: &BlobId) -> ExofsResult<Option<Vec<u8>>> {
    blob_load::content(directory)
}

/// Returns those of `blobs` that no directory names. Fails if any directory reachable from the root cannot be read. The names
/// must be locked.
pub(crate) fn without_name(blobs: &[BlobId]) -> ExofsResult<Vec<BlobId>> {
    // The first systems stored a transformed identifier in the entries.
    let mut wanted: BTreeSet<[u8; 32]> = BTreeSet::new();
    for blob in blobs {
        wanted.insert(blob.0);
        wanted.insert(object_id_from_blob_id(blob).0);
    }
    let mut named: BTreeSet<[u8; 32]> = BTreeSet::new();
    for_each_name(|object| {
        if wanted.contains(object) {
            named.insert(*object);
        }
    })?;
    let mut out = Vec::new();
    out.try_reserve_exact(blobs.len()).map_err(|_| ExofsError::NoMemory)?;
    out.extend(blobs.iter().filter(|b| !named.contains(&b.0) && !named.contains(&object_id_from_blob_id(b).0)));
    Ok(out)
}

/// How many names lead to `blob`. Fails like `without_name`, only if its record was lost. The names must be locked.
pub(crate) fn count(blob: &BlobId) -> ExofsResult<u32> {
    if let Some(names) = attributes::names(blob) {
        return Ok(names);
    }
    let native = object_id_from_blob_id(blob).0;
    let mut names = 0;
    for_each_name(|object| names += u32::from(*object == blob.0 || *object == native))?;
    attributes::has_names(*blob, names);
    Ok(names)
}

/// Calls `visit` with the identifier found under every name of the tree.
fn for_each_name(mut visit: impl FnMut(&[u8; 32])) -> ExofsResult<()> {
    let mut seen: BTreeSet<[u8; 32]> = BTreeSet::new();
    let mut todo: Vec<[u8; 32]> = Vec::new();
    let mut next = Some(ROOT.0);
    while let Some(id) = next.take().or_else(|| todo.pop()) {
        if !seen.insert(id) {
            continue;
        }
        let list = match current_list(&BlobId(id))? {
            Some(list) => list,
            None => {
                let native = BlobId(object_id_from_blob_id(&BlobId(id)).0);
                current_list(&native)?.ok_or(ExofsError::ObjectNotFound)?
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
