//! blob_load.rs — Using blobs that may have to be read from the disk first.
//!
//! Between the moment a task finds that a blob is not in the cache and the moment it
//! has read it, another task may load it, change it, and even save it. The copy read
//! from the disk must never replace that newer content. In the same way, a blob may
//! leave the cache at any time once saved: every access starts again if it did.

use alloc::sync::Arc;
use alloc::vec::Vec;

use super::epoch_commit::commit_and_wait;
use super::object_store;
use crate::fs::exofs::cache::blob_cache::{BlobSnapshot, BLOB_CACHE};
use crate::fs::exofs::core::{BlobId, ExofsError, ExofsResult};
use crate::fs::exofs::storage::virtio_adapter::has_global_disk;

/// Brings a blob into the cache. `false` if it exists neither there nor on the disk.
pub(crate) fn load_into_cache(blob_id: &BlobId) -> ExofsResult<bool> {
    loop {
        if BLOB_CACHE.contains(blob_id) {
            return Ok(true);
        }
        let before = object_store::stored_state(blob_id);
        let Some(content) = object_store::load_blob_pages_if_available(blob_id)? else {
            return Ok(BLOB_CACHE.contains(blob_id));
        };
        // Saved again since then: what was just read is out of date.
        let up_to_date = || object_store::stored_state(blob_id) == before;
        if BLOB_CACHE.insert_pages_if_absent(*blob_id, content, up_to_date)? {
            return Ok(true);
        }
    }
}

/// Content of a blob in one piece, `None` if it does not exist. `NoMemory` for a large file:
/// only for small objects, such as directories. See `read_at` and `freeze`.
pub(crate) fn content(blob_id: &BlobId) -> ExofsResult<Option<Arc<[u8]>>> {
    loop {
        if let Some(content) = BLOB_CACHE.get_checked(blob_id)? {
            return Ok(Some(content));
        }
        if !load_into_cache(blob_id)? {
            return Ok(None);
        }
    }
}

/// Content of a blob at this instant, whatever its size, `None` if it does not exist.
pub(crate) fn freeze(blob_id: &BlobId) -> ExofsResult<Option<BlobSnapshot>> {
    loop {
        if let Some(content) = BLOB_CACHE.freeze(blob_id)? {
            return Ok(Some(content));
        }
        if !load_into_cache(blob_id)? {
            return Ok(None);
        }
    }
}

/// Part of a blob; `BlobNotFound` if it does not exist.
pub(crate) fn read_at(blob_id: &BlobId, offset: usize, count: usize) -> ExofsResult<Vec<u8>> {
    loop {
        match BLOB_CACHE.read_at(blob_id, offset, count) {
            Err(ExofsError::BlobNotFound) if load_into_cache(blob_id)? => {}
            result => return result,
        }
    }
}

/// Changes part of a blob, which is created if it does not exist.
pub(crate) fn write_at(blob_id: BlobId, offset: usize, bytes: &[u8]) -> ExofsResult<usize> {
    loop {
        match BLOB_CACHE.write_at(blob_id, offset, bytes) {
            Err(ExofsError::BlobNotFound) => load_or_create(blob_id)?,
            result => return result,
        }
    }
}

/// Adds `bytes` at the end of a blob, and returns where they are. The end is read and the bytes are put in one step of
/// the cache: of two programs that add at once, the second one finds the other end.
pub(crate) fn append(blob_id: BlobId, bytes: &[u8]) -> ExofsResult<usize> {
    load_or_create(blob_id)?;
    loop {
        let start = BLOB_CACHE.len(&blob_id).unwrap_or(0);
        let size = start.saturating_add(bytes.len());
        let added = with_room(blob_id, size, || BLOB_CACHE.write_at_if(blob_id, start, bytes, |len| len == start));
        match added {
            Ok(Some(_)) => return Ok(start),
            Ok(None) => {}
            Err(ExofsError::BlobNotFound) => load_or_create(blob_id)?,
            Err(error) => return Err(error),
        }
    }
}

/// Changes the size of a blob, which is created if it does not exist.
pub(crate) fn resize(blob_id: BlobId, size: usize) -> ExofsResult<()> {
    loop {
        match BLOB_CACHE.resize(blob_id, size) {
            Err(ExofsError::BlobNotFound) => load_or_create(blob_id)?,
            result => return result,
        }
    }
}

/// `NoSpace` if the disk cannot take this blob with `size` bytes beside all that is not saved yet. A program
/// then knows that its file does not fit while it writes it, not once it has ended.
///
/// `just_saved`: what is still not saved did not fit, and must not stop the others.
fn check_room(blob_id: &BlobId, size: usize, just_saved: bool) -> ExofsResult<()> {
    let grows = BLOB_CACHE.len(blob_id).is_none_or(|len| size > len);
    if blob_id.is_volatile() || !grows && BLOB_CACHE.is_dirty(blob_id) {
        return Ok(());
    }
    let Some(room) = object_store::room_for(blob_id)? else { return Ok(()) };
    let own = (size as u64).div_ceil(room.block_size);
    let is_room_for = |others: u64| {
        let all = own.saturating_add(others);
        // The new version is written before the old one gives its blocks back.
        all <= room.unused && (room.given_back >= own || all + room.reserve <= room.unused + room.given_back)
    };
    // First as if nothing in the cache were saved, and all of it went to the same place: known without looking
    // at each blob.
    let cached = BLOB_CACHE.used_bytes() / room.block_size + BLOB_CACHE.n_entries() as u64;
    if is_room_for(cached) && own.saturating_add(cached) <= room.largest {
        return Ok(());
    }
    // A content is in one piece on the disk: enough free blocks here and there are no room for a large one.
    let fits = |mut sizes: Vec<u64>| {
        let others = sizes.iter().sum();
        sizes.try_reserve(1).map_err(|_| ExofsError::NoMemory)?;
        sizes.push(own);
        Ok(is_room_for(others) && object_store::could_save(&mut sizes)?)
    };
    if just_saved && fits(Vec::new())? || fits(BLOB_CACHE.unsaved_sizes(room.block_size, blob_id)?)? {
        Ok(())
    } else {
        Err(ExofsError::NoSpace)
    }
}

/// True if there is room for this blob with `size` bytes, without saving anything first. Never waits for the disk once
/// [`object_store::is_ready`].
pub(crate) fn has_much_room(blob_id: &BlobId, size: usize) -> bool {
    check_room(blob_id, size, false).is_ok()
}

/// Runs `change`, that gives `size` bytes to a blob, if there is room for it.
fn with_room<T>(blob_id: BlobId, size: usize, change: impl Fn() -> ExofsResult<T>) -> ExofsResult<T> {
    let attempt = |just_saved| check_room(&blob_id, size, just_saved).and_then(|()| change());
    match attempt(false) {
        Err(ExofsError::NoSpace) if has_global_disk() => {
            // A save gives back the room of what was removed, and what is saved can leave the memory. If it
            // fails, the second attempt fails as well, and says it.
            let _ = commit_and_wait();
            attempt(true)
        }
        result => result,
    }
}

/// [`write_at`], for a program.
pub(crate) fn write(blob_id: BlobId, offset: usize, bytes: &[u8]) -> ExofsResult<usize> {
    load_or_create(blob_id)?;
    let size = offset.saturating_add(bytes.len()).max(BLOB_CACHE.len(&blob_id).unwrap_or(0));
    with_room(blob_id, size, || write_at(blob_id, offset, bytes))
}

/// [`resize`], for a program.
pub(crate) fn set_size(blob_id: BlobId, size: usize) -> ExofsResult<()> {
    load_or_create(blob_id)?;
    with_room(blob_id, size, || resize(blob_id, size))
}

/// Brings a blob into the cache, empty if it does not exist.
pub(crate) fn load_or_create(blob_id: BlobId) -> ExofsResult<()> {
    loop {
        let before = object_store::stored_state(&blob_id);
        if load_into_cache(&blob_id)? {
            return Ok(());
        }
        let still_missing = || object_store::stored_state(&blob_id) == before;
        if BLOB_CACHE.insert_if_absent(blob_id, Vec::new(), false, still_missing)? {
            return Ok(());
        }
    }
}
