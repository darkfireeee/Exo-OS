//! # syscall/fs_bridge/path_ops/names.rs — Names and the blobs behind them
//!
//! A blob (file or directory content) keeps its identifier for life: renaming only
//! changes the lists of names. Consequences handled here:
//! - an identifier derived from a path may still be in use under another name;
//! - removing a name removes the content only if it was the last one.

use alloc::collections::BTreeSet;
use alloc::vec::Vec;
use spin::Mutex;

use super::super::*;
use super::resolution::{
    allocate_fresh_file_blob, blob_id_to_object_id, path_entry, split_parent_and_leaf,
    upsert_parent_entry,
};

use crate::security::capability::files;
use crate::fs::elf_loader_impl::cache as elf_cache;
use crate::fs::exofs::cache::BLOB_CACHE;
use crate::fs::exofs::core::BlobId;
use crate::fs::exofs::path::path_component::PathComponent;
use crate::fs::exofs::path::symlink::invalidate_symlink;
use crate::fs::exofs::syscall::object_fd::OBJECT_TABLE;
use crate::fs::exofs::syscall::{attributes, blob_names, object_store};

/// Files that were given a second name since the boot.
static LINKED_BLOBS: Mutex<BTreeSet<BlobId>> = Mutex::new(BTreeSet::new());

/// What a reboot does to everything this layer only keeps in RAM.
#[cfg(test)]
pub fn forget_ram_state() {
    LINKED_BLOBS.lock().clear();
    DEFERRED_UNLINK_BLOBS.lock().clear();
    NEXT_UNLINK_GEN.store(1, core::sync::atomic::Ordering::Relaxed);
    SHARED_BLOB_FRAMES.lock().clear();
    crate::fs::exofs::syscall::attributes::forget_all();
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
    forget_rights(blob);
}

/// Blob to change when the file `path` is about to be written.
///
/// The file of a program that runs never changes: the name gets a new blob, which starts as a copy
/// or empty, and the next start uses it. With several names this would split the file in
/// two: it is refused, like a running program on other systems.
///
/// `path` is normalized, without symbolic links; the names must be locked.
pub fn blob_to_change(path: &[u8], keep_content: bool, pid: u32) -> Result<BlobId, FsBridgeError> {
    let (blob, kind) = path_entry(path)?;
    if !elf_cache::is_running(&blob) {
        elf_cache::forget_image(&blob);
        return Ok(blob);
    }
    if blob_names::has_several_names(&blob).map_err(exofs_to_bridge_error)? {
        return Err(FsBridgeError::TextBusy);
    }
    let (parent, leaf) = split_parent_and_leaf(path)?;
    let content = if keep_content { snapshot_blob(&blob)? } else { Vec::new() };
    let new = allocate_fresh_file_blob(path)?;
    BLOB_CACHE.insert_dirty(new, content).map_err(exofs_to_bridge_error)?;
    if let Some(rights) = attributes::get(&blob) {
        attributes::update(new, |new| *new = rights);
    }
    note_written_file(path, new);
    name_new_blob(&parent, &leaf, new, kind)?;
    crate::security::activity::has_moved(&blob, new, pid);
    if files::may_change_opened(pid, &blob, false) {
        files::made(pid, &new);
    }
    name_removed(blob, kind, pid)?;
    Ok(new)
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
        || SHARED_BLOB_FRAMES.lock().has_any_of(blob)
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
    files::gone(&blob);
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
        None => {
            files::gone(&blob);
            blob_names::request_removal(blob);
        }
    }
}

/// Called right after a name of `blob` was removed from its directory. An open file
/// keeps its content until it is closed.
pub fn name_removed(blob: BlobId, kind: u8, pid: u32) -> Result<(), FsBridgeError> {
    let is_symlink = kind == PATH_INDEX_KIND_SYMLINK;
    if OBJECT_TABLE.open_count_for(&blob) != 0 {
        // The saves wait until it is closed, even if the system restarts meanwhile or if
        // the list just below is full.
        blob_names::request_removal(blob);
        return mark_deferred_unlink_for_pid(blob, is_symlink, pid);
    }
    drop_unnamed_blob(blob, is_symlink);
    Ok(())
}
