//! What is not on the disk yet.

use alloc::vec::Vec;

use super::super::cache_stats::CACHE_STATS;
use crate::fs::exofs::core::{BlobId, ExofsError, ExofsResult};

// ─────────────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
use crate::fs::exofs::test_support::TestUnwrapExt;
use super::cache::BlobCache;
use super::snapshot::BlobSnapshot;

impl BlobCache {

    /// Marks an entry as dirty (unsynchronized).
    pub fn mark_dirty(&self, id: &BlobId) -> ExofsResult<()> {
        let mut inner = self.inner.lock();
        match inner.map.get_mut(id) {
            Some(e) => {
                if !e.dirty {
                    e.dirty = true;
                    CACHE_STATS.record_dirty_add(e.len());
                }
                Ok(())
            }
            None => Err(ExofsError::ObjectNotFound),
        }
    }

    /// Returns IDs of all entries that still have to be saved.
    #[cfg(test)]
    pub fn dirty_ids(&self) -> Vec<BlobId> {
        let inner = self.inner.lock();
        inner
            .map
            .iter()
            .filter(|(k, e)| e.dirty && !k.is_volatile())
            .map(|(k, _)| *k)
            .collect()
    }

    /// Blocks that the next save needs, without those of `except`.
    pub fn unsaved_blocks(&self, block_size: u64, except: &BlobId) -> u64 {
        let inner = self.inner.lock();
        let unsaved = inner.map.iter().filter(|(k, e)| e.dirty && !k.is_volatile() && *k != except);
        unsaved.map(|(_, e)| (e.len() as u64).div_ceil(block_size)).sum()
    }

    /// Same, blob by blob, with room for one more.
    pub fn unsaved_sizes(&self, block_size: u64, except: &BlobId) -> ExofsResult<Vec<u64>> {
        let inner = self.inner.lock();
        let unsaved = || inner.map.iter().filter(|(k, e)| e.dirty && !k.is_volatile() && *k != except);
        let mut sizes = Vec::new();
        sizes.try_reserve_exact(unsaved().count() + 1).map_err(|_| ExofsError::NoMemory)?;
        sizes.extend(unsaved().map(|(_, e)| (e.len() as u64).div_ceil(block_size)));
        Ok(sizes)
    }

    /// True if at least one entry still has to be saved.
    pub fn has_dirty(&self) -> bool {
        let inner = self.inner.lock();
        inner.map.iter().any(|(k, e)| e.dirty && !k.is_volatile())
    }

    /// Freezes everything that still has to be saved, at one single instant.
    ///
    /// A user operation that changes two blobs (a rename changes two directories)
    /// is therefore seen in the order it was done, never backwards.
    ///
    /// `register` runs under the cache lock, just before the content is frozen.
    /// It must not use the cache.
    pub fn snapshot_dirty<R>(
        &self,
        register: impl FnOnce(&[BlobId]) -> ExofsResult<R>,
    ) -> ExofsResult<(Vec<BlobSnapshot>, R)> {
        let inner = self.inner.lock();
        let dirty = || inner.map.iter().filter(|(k, e)| e.dirty && !k.is_volatile());
        let count = dirty().count();
        let mut ids = Vec::new();
        let mut out = Vec::new();
        ids.try_reserve_exact(count).map_err(|_| ExofsError::NoMemory)?;
        out.try_reserve_exact(count).map_err(|_| ExofsError::NoMemory)?;
        ids.extend(dirty().map(|(k, _)| *k));
        let registered = register(&ids)?;
        for (id, entry) in dirty() {
            out.push(BlobSnapshot::of(*id, entry)?);
        }
        Ok((out, registered))
    }

    /// Marks an entry as clean if its content is still the one that was saved.
    ///
    /// Returns `false` if the blob changed (or left the cache) in the meantime:
    /// its newer content still has to be saved.
    pub fn mark_clean_if(&self, id: &BlobId, version: u64) -> bool {
        let mut inner = self.inner.lock();
        match inner.map.get_mut(id) {
            Some(e) if e.version == version => {
                if e.dirty {
                    let sz = e.len();
                    e.dirty = false;
                    CACHE_STATS.record_dirty_flush(sz);
                }
                true
            }
            _ => false,
        }
    }

    /// Marks an entry as clean, whatever its content. Only valid when nobody else
    /// can modify the blob; otherwise use `mark_clean_if`.
    pub fn mark_clean(&self, id: &BlobId) -> ExofsResult<()> {
        let mut inner = self.inner.lock();
        match inner.map.get_mut(id) {
            Some(e) => {
                if e.dirty {
                    let sz = e.len();
                    e.dirty = false;
                    CACHE_STATS.record_dirty_flush(sz);
                }
                Ok(())
            }
            None => Err(ExofsError::ObjectNotFound),
        }
    }

    /// Returns true if entry is present and dirty.
    pub fn is_dirty(&self, id: &BlobId) -> bool {
        self.inner
            .lock()
            .map
            .get(id)
            .map(|entry| entry.dirty)
            .unwrap_or(false)
    }

    /// Returns data of all dirty entries for disk write.
    ///
    /// The caller is responsible for calling `mark_clean()` after successful write.
    #[cfg(test)]
    pub fn collect_dirty(&self) -> Vec<(BlobId, Box<[u8]>)> {
        let inner = self.inner.lock();
        inner
            .map
            .iter()
            .filter(|(_, e)| e.dirty)
            .filter_map(|(id, e)| e.to_vec().ok().map(|data| (*id, data.into_boxed_slice())))
            .collect()
    }
}
