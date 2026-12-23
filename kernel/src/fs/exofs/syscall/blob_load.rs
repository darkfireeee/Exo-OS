//! blob_load.rs — Using blobs that may have to be read from the disk first.
//!
//! Between the moment a task finds that a blob is not in the cache and the moment it
//! has read it, another task may load it, change it, and even save it. The copy read
//! from the disk must never replace that newer content. In the same way, a blob may
//! leave the cache at any time once saved: every access starts again if it did.

use alloc::sync::Arc;
use alloc::vec::Vec;

use super::object_store;
use crate::fs::exofs::cache::blob_cache::{BlobSnapshot, BLOB_CACHE};
use crate::fs::exofs::core::{BlobId, ExofsError, ExofsResult};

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

/// Changes the size of a blob, which is created if it does not exist.
pub(crate) fn resize(blob_id: BlobId, size: usize) -> ExofsResult<()> {
    loop {
        match BLOB_CACHE.resize(blob_id, size) {
            Err(ExofsError::BlobNotFound) => load_or_create(blob_id)?,
            result => return result,
        }
    }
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
