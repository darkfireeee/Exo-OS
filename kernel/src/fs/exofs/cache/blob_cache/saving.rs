//! What is not on the disk yet.

use alloc::vec::Vec;

use super::cache::{cost, stuck_pages, BlobCache, BlobCacheInner};
use super::entry::Frozen;
use crate::fs::exofs::core::{BlobId, ExofsError, ExofsResult};
use crate::fs::exofs::store::Unsaved;

impl Frozen {
    pub fn id(&self) -> BlobId {
        self.id
    }
}

impl BlobCacheInner {
    /// Counts again, from the contents themselves, all that is told of them together: a fault of the kernel, or damaged code, may
    /// have left it in the middle of a change. What has to be saved is still marked in each of them.
    pub(super) fn count_again(&mut self) {
        let mut unsaved = crate::memory::utils::map::Set::new();
        (self.held, self.stuck, self.cost) = (0, 0, 0);
        for (id, entry) in &mut self.map {
            entry.count_again();
            self.held += entry.held();
            self.stuck += stuck_pages(id, entry);
            self.cost += cost(id, entry);
            if entry.dirty && !id.is_volatile() {
                unsaved.insert(*id);
            }
        }
        // The former one may be anything: it is not even taken apart.
        core::mem::forget(core::mem::replace(&mut self.unsaved, unsaved));
    }
}

impl BlobCache {
    /// True if at least one content still has to be saved.
    pub fn has_dirty(&self) -> bool {
        !self.lock().unsaved.is_empty()
    }

    /// What the next save writes.
    pub fn unsaved(&self) -> Unsaved {
        let inner = self.lock();
        Unsaved { contents: inner.unsaved.len() as u64, blocks: inner.cost }
    }

    /// Freezes everything that still has to be saved, at one single instant.
    ///
    /// A user operation that changes two blobs (a rename changes two directories)
    /// is therefore seen in the order it was done, never backwards. `also` belongs to the same instant.
    pub fn freeze_dirty<T>(&self, also: impl FnOnce() -> ExofsResult<T>) -> ExofsResult<(Vec<Frozen>, T)> {
        let inner = &mut *self.lock();
        let mut out = Vec::new();
        out.try_reserve_exact(inner.unsaved.len()).map_err(|_| ExofsError::NoMemory)?;
        // The list stays where it is: a fault of the kernel in the middle must not lose it.
        for id in inner.unsaved.iter() {
            if let Some(entry) = inner.map.get_mut(id) {
                out.push(entry.freeze(*id)?);
            }
        }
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

    /// A change that was cut is taken back, and what is told of all the contents together is counted again.
    #[cold]
    pub(super) fn make_whole(&self, inner: &mut BlobCacheInner) {
        let is_taken_back = inner.take_back_names().is_ok();
        inner.count_again();
        if is_taken_back {
            self.inner.is_sound_again();
        }
    }

    /// For who doubts what is here, after a fault of the kernel.
    pub fn count_again(&self) {
        self.make_whole(&mut self.inner.lock());
    }

    pub fn was_cut(&self) -> bool {
        self.inner.was_cut()
    }

    /// Returns true if entry is present and dirty.
    pub fn is_dirty(&self, id: &BlobId) -> bool {
        self.lock().unsaved.contains(id)
    }

    /// Returns IDs of all entries that still have to be saved.
    #[cfg(test)]
    pub fn dirty_ids(&self) -> Vec<BlobId> {
        self.lock().unsaved.iter().copied().collect()
    }
}
