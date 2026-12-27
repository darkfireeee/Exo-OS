//! What one save writes, frozen at one moment.

use super::super::{attributes, blob_names};
use super::super::object_store::{self, BlobWrite, PublishOutcome, WriteTickets};
use crate::security::activity::on_disk;
use crate::fs::exofs::cache::blob_cache::{BlobSnapshot, BLOB_CACHE};
use crate::fs::exofs::core::types::BlobId;
use crate::fs::exofs::core::{ExofsError, ExofsResult};
use crate::fs::exofs::path::path_index::is_directory_list;
use alloc::vec::Vec;

// ─────────────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
use crate::fs::exofs::test_support::TestUnwrapExt;

// ─────────────────────────────────────────────────────────────────────────────
// Commit logic
// ─────────────────────────────────────────────────────────────────────────────

/// Everything one commit saves, frozen at one instant.
pub(super) struct SaveSet {
    /// Blobs without a name any more, to remove from the disk.
    pub(super) removals: Vec<BlobId>,
    /// Changed blobs, and their registrations in the same order.
    pub(super) blobs: Vec<BlobSnapshot>,
    tickets: WriteTickets,
}

impl SaveSet {
    /// What an attack has done to files is never saved without what they were before.
    pub(super) fn with_the_copies() -> ExofsResult<Self> {
        /// A program that spoils files all the time is stopped long before.
        const TURNS: usize = 4;
        on_disk::before_a_save();
        let mut set = Self::collect()?;
        for _ in 0..TURNS {
            if !on_disk::before_a_save() {
                break;
            }
            set.removals.iter().copied().for_each(blob_names::request_removal);
            drop(set);
            set = Self::collect()?;
        }
        Ok(set)
    }

    fn collect() -> ExofsResult<Self> {
        // Taken before the content is frozen: the directory that lost the name was
        // changed first, so it is part of what is frozen just below.
        let mut requested = blob_names::take_requested_removals();
        blob_names::remember_waiting(&mut requested);
        attributes::save_with_the_rest();
        let frozen = BLOB_CACHE.snapshot_dirty(WriteTickets::register);
        let (blobs, tickets) = match frozen {
            Ok(frozen) => frozen,
            Err(e) => {
                requested.into_iter().for_each(blob_names::request_removal);
                return Err(e);
            }
        };
        let removals = select_removals(requested, &blobs);
        Ok(Self {
            removals,
            blobs,
            tickets,
        })
    }

    fn write(&self, index: usize) -> BlobWrite<'_> {
        let blob = &self.blobs[index];
        BlobWrite {
            write_id: self.tickets.id(index),
            blob_id: blob.id(),
            version: blob.version(),
            data: blob,
        }
    }

    /// True for the list of names of a directory.
    fn is_list(&self, index: usize) -> bool {
        let mut prefix = [0u8; 6];
        self.blobs[index].read_into(0, &mut prefix);
        is_directory_list(&prefix)
    }

    /// Saves these blobs and removes `removals`, in one step.
    fn save_group(&self, group: &[usize], removals: &[BlobId]) -> ExofsResult<()> {
        let files = group.iter().any(|&i| !self.is_list(i));
        let mut writes = with_room(group.len())?;
        writes.extend(group.iter().map(|&i| self.write(i)));
        let outcomes = object_store::save_blobs(&writes, removals, files, true)?;
        for (write, outcome) in writes.iter().zip(outcomes) {
            // What changed since it was frozen keeps waiting for the next commit.
            if outcome == PublishOutcome::Published {
                BLOB_CACHE.mark_clean_if(&write.blob_id, write.version);
            }
        }
        Ok(())
    }

    /// Saves everything in one step or, when the disk is too full for that, as much
    /// as possible. `NoSpace` tells that something could not be saved.
    pub(super) fn save(&self) -> ExofsResult<()> {
        if self.blobs.is_empty() && self.removals.is_empty() {
            return Ok(());
        }
        let mut all = with_room(self.blobs.len())?;
        all.extend(0..self.blobs.len());
        let result = match self.save_group(&all, &self.removals) {
            Err(ExofsError::NoSpace) => self.save_what_fits(),
            result => result,
        };
        if result.is_err() {
            // Asked again: a blob already removed is skipped by the next commit.
            self.removals.iter().copied().for_each(blob_names::request_removal);
        }
        result
    }

    /// Disk too full to hold the old and the new version of everything.
    ///
    /// The names come first, with the removals, because they free space and because a
    /// file without a name would be lost for good. A new file is listed empty until its
    /// content is saved. Then each file is saved on its own if it fits; otherwise its
    /// previous version stays intact.
    fn save_what_fits(&self) -> ExofsResult<()> {
        const EMPTY: &[u8] = &[];
        let mut files = with_room(self.blobs.len())?;
        let mut names = with_room(self.blobs.len())?;
        for (index, blob) in self.blobs.iter().enumerate() {
            if self.is_list(index) {
                names.push(self.write(index));
                continue;
            }
            files.push(index);
            if object_store::lookup_mapping(&blob.id())?.is_none() {
                // Version 0: older than any real content.
                names.push(BlobWrite {
                    data: &EMPTY,
                    version: 0,
                    ..self.write(index)
                });
            }
        }
        let mut result = object_store::save_blobs(&names, &self.removals, false, true);
        if matches!(result, Err(ExofsError::NoSpace)) && !self.removals.is_empty() {
            // Not a single block left for the lists: free the removed files first.
            let _ = object_store::save_blobs(&[], &self.removals, false, true)?;
            result = object_store::save_blobs(&names, &[], false, true);
        }
        let named = match result {
            Ok(outcomes) => {
                for (write, outcome) in names.iter().zip(outcomes) {
                    if write.version != 0 && outcome == PublishOutcome::Published {
                        BLOB_CACHE.mark_clean_if(&write.blob_id, write.version);
                    }
                }
                true
            }
            Err(ExofsError::NoSpace) => false,
            Err(e) => return Err(e),
        };
        drop(names);

        let mut complete = named;
        if !named {
            // Their names could not be saved: new files would never be found again.
            files.retain(|&i| {
                matches!(object_store::lookup_mapping(&self.blobs[i].id()), Ok(Some(_)))
            });
        }
        // Halves a group until each part fits, or until a single file does not.
        let mut start = 0usize;
        let mut len = files.len();
        while start < files.len() {
            len = len.min(files.len() - start);
            match self.save_group(&files[start..start + len], &[]) {
                Ok(()) => {
                    start += len;
                    len = len.saturating_mul(2);
                }
                Err(ExofsError::NoSpace) if len > 1 => len /= 2,
                Err(ExofsError::NoSpace) => {
                    complete = false;
                    start += 1;
                }
                Err(e) => return Err(e),
            }
        }
        if complete {
            Ok(())
        } else {
            Err(ExofsError::NoSpace)
        }
    }
}

/// Empty list with room for `len` elements (OOM-02).
fn with_room<T>(len: usize) -> ExofsResult<Vec<T>> {
    let mut list = Vec::new();
    list.try_reserve_exact(len)
        .map_err(|_| ExofsError::NoMemory)?;
    Ok(list)
}

/// Keeps the requested removals that are safe now, and asks again for the others.
fn select_removals(mut candidates: Vec<BlobId>, blobs: &[BlobSnapshot]) -> Vec<BlobId> {
    let frozen = |id: &BlobId| blobs.binary_search_by_key(id, |b| b.id()).ok().map(|i| &blobs[i]);
    candidates.retain(|blob| {
        let saving = frozen(blob).is_some();
        // Never saved, or already removed: there is nothing to free.
        if !saving && !matches!(object_store::lookup_mapping(blob), Ok(Some(_))) {
            return false;
        }
        let wait = saving || blob_names::is_in_use(blob);
        if wait {
            blob_names::request_removal(*blob);
        }
        !wait
    });
    if candidates.is_empty() {
        return candidates;
    }
    // Names as they will be on disk after this commit: the lists being saved, and for
    // the others what is on disk already.
    let nameless = blob_names::without_name(&candidates, |id| match frozen(id) {
        Some(blob) => blob.to_vec().map(Some),
        None => object_store::load_blob_data_if_available(id),
    });
    match nameless {
        Ok(nameless) => nameless,
        Err(_) => {
            // A directory cannot be read: a name may be hiding there. Keep everything.
            candidates.into_iter().for_each(blob_names::request_removal);
            Vec::new()
        }
    }
}
