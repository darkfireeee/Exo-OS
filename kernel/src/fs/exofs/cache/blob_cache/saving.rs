//! What is not on the disk yet.

use alloc::vec::Vec;

use super::cache::BlobCache;
use super::entry::Frozen;
use crate::fs::exofs::core::{BlobId, ExofsError, ExofsResult};
use crate::fs::exofs::store::Unsaved;

impl Frozen {
    pub fn id(&self) -> BlobId {
        self.id
    }
}

impl BlobCache {
    /// True if at least one content still has to be saved.
    pub fn has_dirty(&self) -> bool {
        !self.inner.lock().unsaved.is_empty()
    }

    /// What the next save writes.
    pub fn unsaved(&self) -> Unsaved {
        let inner = self.inner.lock();
        Unsaved { contents: inner.unsaved.len() as u64, blocks: inner.cost }
    }

    /// Freezes everything that still has to be saved, at one single instant.
    ///
    /// A user operation that changes two blobs (a rename changes two directories)
    /// is therefore seen in the order it was done, never backwards. `also` belongs to the same instant.
    pub fn freeze_dirty<T>(&self, also: impl FnOnce() -> ExofsResult<T>) -> ExofsResult<(Vec<Frozen>, T)> {
        let mut inner = self.inner.lock();
        let mut out = Vec::new();
        out.try_reserve_exact(inner.unsaved.len()).map_err(|_| ExofsError::NoMemory)?;
        let ids = core::mem::take(&mut inner.unsaved);
        let result = ids.iter().filter_map(|id| inner.map.get_mut(id).map(|entry| entry.freeze(*id))).try_for_each(|frozen| frozen.map(|frozen| out.push(frozen)));
        inner.unsaved = ids;
        result?;
        Ok((out, also()?))
    }

    /// The disk has what was frozen. What has changed meanwhile still has to be saved.
    pub fn is_saved(&self, frozen: &Frozen) {
        // It may have been removed since.
        let _ = self.change(&frozen.id, |entry| {
            entry.is_saved(frozen);
            Ok(())
        });
    }

    /// Returns true if entry is present and dirty.
    pub fn is_dirty(&self, id: &BlobId) -> bool {
        self.inner.lock().unsaved.contains(id)
    }

    /// Returns IDs of all entries that still have to be saved.
    #[cfg(test)]
    pub fn dirty_ids(&self) -> Vec<BlobId> {
        self.inner.lock().unsaved.iter().copied().collect()
    }
}
