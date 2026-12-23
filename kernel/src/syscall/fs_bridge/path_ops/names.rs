//! # syscall/fs_bridge/path_ops/names.rs — Names and the blobs behind them
//!
//! A blob (file or directory content) keeps its identifier for life: renaming only
//! changes the lists of names. Consequences handled here:
//! - an identifier derived from a path may still be in use under another name;
//! - removing a name removes the content only if it was the last one.

use alloc::collections::BTreeSet;
use spin::Mutex;

use super::super::*;
use super::resolution::{blob_id_to_object_id, upsert_parent_entry};

use crate::fs::exofs::cache::BLOB_CACHE;
use crate::fs::exofs::core::BlobId;
use crate::fs::exofs::path::path_component::PathComponent;
use crate::fs::exofs::path::symlink::invalidate_symlink;
use crate::fs::exofs::syscall::object_fd::OBJECT_TABLE;
use crate::fs::exofs::syscall::{blob_names, object_store};

/// Files that were given a second name since the boot.
static LINKED_BLOBS: Mutex<BTreeSet<BlobId>> = Mutex::new(BTreeSet::new());

/// What a reboot does to everything this layer only keeps in RAM.
#[cfg(test)]
pub fn forget_ram_state() {
    LINKED_BLOBS.lock().clear();
    DEFERRED_UNLINK_BLOBS.lock().clear();
    NEXT_UNLINK_GEN.store(1, core::sync::atomic::Ordering::Relaxed);
    SHARED_BLOB_FRAMES.lock().clear();
    FILE_MODE_TABLE.lock().clear();
    FILE_TIMES_TABLE.lock().clear();
    BLOB_EXEC_POLICY.lock().clear();
    crate::syscall::fs_bridge::cwd::forget_dir_paths();
}

/// Gives its first name to a blob just created. On error the blob is forgotten: without
/// a name it would stay on the disk forever.
pub fn name_new_blob(
    parent_path: &[u8],
    leaf: &PathComponent,
    blob: BlobId,
    kind: u8,
) -> Result<(), FsBridgeError> {
    upsert_parent_entry(parent_path, leaf, blob, kind).inspect_err(|_| forget_content(&blob))
}

/// Removes everything known in RAM about a blob.
fn forget_content(blob: &BlobId) {
    BLOB_CACHE.invalidate(blob);
    remove_mode(blob);
    remove_times(blob);
}

/// Records that `blob` now has several names.
pub fn note_hard_link(blob: BlobId) {
    LINKED_BLOBS.lock().insert(blob);
}

/// True if this identifier cannot be given to a new file or directory.
pub fn blob_id_in_use(blob: &BlobId) -> Result<bool, FsBridgeError> {
    Ok(OBJECT_TABLE.open_count_for(blob) != 0
        || is_deferred_unlink(blob)
        || BLOB_CACHE.contains(blob)
        // Pages shared by `mmap` are written back into the blob they came from.
        || SHARED_BLOB_FRAMES.lock().iter().any(|page| page.blob_id == *blob)
        || object_store::lookup_mapping(blob)
            .map_err(exofs_to_bridge_error)?
            .is_some())
}

/// True if another name may still lead to `blob`, whose name was just removed.
fn may_have_another_name(blob: &BlobId) -> bool {
    let saved = matches!(object_store::lookup_mapping(blob), Ok(Some(_)));
    let linked = LINKED_BLOBS.lock().contains(blob);
    // A link made before the last boot is only known by the directories. It matters if
    // the cache holds changes that are not on disk; otherwise the content can be read
    // again, and the next save checks the names before freeing anything.
    if !linked && !(saved && BLOB_CACHE.is_dirty(blob)) {
        return false;
    }
    let unnamed = blob_names::without_name(&[*blob], blob_names::current_list);
    // Unreadable directory: a name may be hiding in it.
    !unnamed.is_ok_and(|list| list.contains(blob))
}

/// Called once a name of `blob` is gone and nobody has it open: forgets the content if
/// that was the last name. The names must be locked.
fn drop_unnamed_blob(blob: BlobId, is_symlink: bool) {
    if may_have_another_name(&blob) {
        return;
    }
    LINKED_BLOBS.lock().remove(&blob);
    if is_symlink {
        invalidate_symlink(&blob_id_to_object_id(blob));
    }
    forget_content(&blob);
    // The blocks are given back by the next save, together with the removal of the name.
    blob_names::request_removal(blob);
}

/// Called when a removed file is closed for the last time. A task may be closing its
/// files with locks held: it never waits here.
pub fn removed_blob_closed(blob: BlobId, is_symlink: bool) {
    match blob_names::try_lock_names() {
        Some(_names) => drop_unnamed_blob(blob, is_symlink),
        // Names are changing: the next saves check them, then free the file.
        None => blob_names::request_removal(blob),
    }
}

/// Called right after a name of `blob` was removed from its directory. An open file
/// keeps its content until it is closed.
pub fn name_removed(blob: BlobId, kind: u8, pid: u32) -> Result<(), FsBridgeError> {
    let is_symlink = kind == PATH_INDEX_KIND_SYMLINK;
    if OBJECT_TABLE.open_count_for(&blob) != 0 {
        // If the list is full, the next saves still free the file once it is closed.
        return mark_deferred_unlink_for_pid(blob, is_symlink, pid)
            .inspect_err(|_| blob_names::request_removal(blob));
    }
    drop_unnamed_blob(blob, is_symlink);
    Ok(())
}
