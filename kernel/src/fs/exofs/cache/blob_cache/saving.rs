//! What is not on the disk yet.

use alloc::vec::Vec;

use super::cache::{cost, stuck_pages, BlobCache};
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
        let inner = &mut *self.inner.lock();
        let mut out = Vec::new();
        out.try_reserve_exact(inner.unsaved.len()).map_err(|_| ExofsError::NoMemory)?;
        // The list stays where it is: a fault of the kernel in the middle must not lose it.
        for id in &inner.unsaved {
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

    /// Counts again, from the contents themselves, all that is told of them together: a fault of the kernel, or damaged code, may
    /// have left it in the middle of a change. What has to be saved is still marked in each of them.
    pub fn count_again(&self) {
        let mut guard = self.inner.lock();
        let inner = &mut *guard;
        let mut unsaved = alloc::collections::BTreeSet::new();
        (inner.held, inner.stuck, inner.cost) = (0, 0, 0);
        for (id, entry) in &mut inner.map {
            entry.count_again();
            inner.held += entry.held();
            inner.stuck += stuck_pages(id, entry);
            inner.cost += cost(id, entry);
            if entry.dirty && !id.is_volatile() {
                unsaved.insert(*id);
            }
        }
        // The former one may be anything: it is not even taken apart.
        core::mem::forget(core::mem::replace(&mut inner.unsaved, unsaved));
        self.inner.is_sound_again();
    }

    pub fn was_cut(&self) -> bool {
        self.inner.was_cut()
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
