//! saving.rs — Writes on the disk everything that has changed, in one step.

use alloc::vec::Vec;

use super::task_lock::{may_wait, wait_for_other_task, TaskLock};
use super::{attributes, blob_names};
use crate::fs::exofs::cache::blob_cache::{Frozen, BLOB_CACHE};
use crate::fs::exofs::core::{BlobId, ExofsError, ExofsResult};
use crate::fs::exofs::path::path_index::is_directory_list;
use crate::fs::exofs::store::{self, Change, Save, Store};
use crate::security::activity::on_disk;

/// Right to save, held by one task at a time.
static BUSY: TaskLock = TaskLock::new();

/// The save of the current thread stops here, for good. `tell`: once it is done.
#[cfg(test)]
pub fn give_up(tell: impl FnOnce()) -> ! {
    BUSY.give_up();
    tell();
    loop {
        std::thread::park();
    }
}

#[cfg(test)]
pub fn is_busy() -> bool {
    BUSY.is_locked()
}

/// Everything one save writes, as it was at one instant.
struct SaveSet {
    contents: Vec<Frozen>,
    /// Contents without a name any more.
    gone: Vec<BlobId>,
    rights: attributes::Changed,
}

impl SaveSet {
    /// What an attack has done to files is never saved without what they were before.
    fn with_the_copies(store: &Store) -> ExofsResult<Self> {
        /// A program that spoils files all the time is stopped long before.
        const TURNS: usize = 4;
        on_disk::before_a_save();
        let mut set = Self::collect(store)?;
        for _ in 0..TURNS {
            if !on_disk::before_a_save() {
                break;
            }
            set = Self::collect(store)?;
        }
        Ok(set)
    }

    fn collect(store: &Store) -> ExofsResult<Self> {
        // Taken before the content is frozen: the directory that lost the name was
        // changed first, so it is part of what is frozen just below.
        let requested = blob_names::take_requested_removals()?;
        let (contents, mut rights) = BLOB_CACHE.freeze_dirty(attributes::take_changed)?;
        // A file that came and went between two saves.
        rights.retain(|(blob, rights)| rights.is_some() || store.has_rights(blob));
        let mut set = Self { contents, gone: Vec::new(), rights };
        set.gone = set.select_gone(store, requested);
        // Their records go with them.
        let Self { rights, gone, .. } = &mut set;
        rights.retain(|(blob, _)| gone.binary_search(blob).is_err());
        Ok(set)
    }

    fn is_saving(&self, blob: &BlobId) -> bool {
        self.contents.binary_search_by_key(blob, Frozen::id).is_ok()
    }

    /// Keeps the requested removals that are safe now, and asks again for those that have to wait.
    fn select_gone(&self, store: &Store, mut candidates: Vec<BlobId>) -> Vec<BlobId> {
        candidates.retain(|blob| {
            let is_saving = self.is_saving(blob);
            // Never saved, or already removed: there is nothing to free. If it has a name, there will be another request
            // once that one is taken.
            if !is_saving && !store.has(blob) || attributes::may_have_a_name(blob) {
                return false;
            }
            let waits = is_saving || blob_names::is_in_use(blob);
            if waits {
                blob_names::request_removal(*blob);
            }
            !waits
        });
        candidates
    }

    fn change(frozen: &Frozen, is_file: bool) -> ExofsResult<Change> {
        let mut blocks = Vec::new();
        blocks.try_reserve_exact(frozen.pages.len()).map_err(|_| ExofsError::NoMemory)?;
        blocks.extend(frozen.pages.iter().cloned());
        Ok(Change { blob: frozen.id(), size: frozen.len as u64, kept: frozen.kept, blocks, is_file })
    }

    /// Saves these contents, removes `gone`, and writes `rights`, in one step.
    fn save_group(&self, store: &Store, group: &[usize], gone: &[BlobId], rights: &attributes::Changed) -> ExofsResult<()> {
        let change = |&i: &usize| Self::change(&self.contents[i], !is_list(store, &self.contents[i]));
        let changes = group.iter().map(change).collect::<ExofsResult<Vec<_>>>()?;
        store.save(&Save { changes: &changes, gone, rights })?;
        gone.iter().for_each(attributes::is_gone);
        group.iter().for_each(|&i| BLOB_CACHE.is_saved(&self.contents[i]));
        Ok(())
    }

    /// Saves everything in one step or, when the disk is too full for that, as much
    /// as possible. `NoSpace` tells that something could not be saved.
    fn save(&self, store: &Store) -> ExofsResult<()> {
        let all: Vec<usize> = (0..self.contents.len()).collect();
        let result = match self.save_group(store, &all, &self.gone, &self.rights) {
            Err(ExofsError::NoSpace) => self.save_what_fits(store),
            result => result,
        };
        // Otherwise the next save has all of it again.
        if result.is_ok() {
            blob_names::removals_are_saved();
            attributes::are_saved();
        }
        result
    }

    /// Disk too full to hold the old and the new version of everything.
    ///
    /// The names come first, with the removals, because they free space and because a
    /// file without a name would be lost for good. A new file is listed empty until its
    /// content is saved. Then each file is saved on its own if it fits; otherwise its
    /// previous version stays intact.
    fn save_what_fits(&self, store: &Store) -> ExofsResult<()> {
        let mut files = Vec::new();
        let mut names = Vec::new();
        let mut lists = Vec::new();
        for (index, frozen) in self.contents.iter().enumerate() {
            if is_list(store, frozen) {
                lists.push(index);
                names.push(Self::change(frozen, false)?);
                continue;
            }
            files.push(index);
            if !store.has(&frozen.id()) {
                names.push(Change { blob: frozen.id(), size: 0, kept: 0, blocks: Vec::new(), is_file: false });
            }
        }
        let save = |changes: &[Change], gone: &[BlobId]| {
            store.save(&Save { changes, gone, rights: &self.rights })?;
            gone.iter().for_each(attributes::is_gone);
            Ok(())
        };
        let mut result = save(&names, &self.gone);
        if result == Err(ExofsError::NoSpace) && !self.gone.is_empty() {
            // Not a single block left for the lists: free the removed files first.
            store.save(&Save { gone: &self.gone, ..Save::default() })?;
            self.gone.iter().for_each(attributes::is_gone);
            result = save(&names, &[]);
        }
        let mut is_complete = match result {
            Ok(()) => {
                lists.iter().for_each(|&i| BLOB_CACHE.is_saved(&self.contents[i]));
                true
            }
            Err(ExofsError::NoSpace) => false,
            Err(error) => return Err(error),
        };
        if !is_complete {
            // Their names could not be saved: new files would never be found again.
            files.retain(|&i| store.has(&self.contents[i].id()));
        }
        // Halves a group until each part fits, or until a single file does not.
        let (mut start, mut len) = (0, files.len());
        while start < files.len() {
            len = len.min(files.len() - start);
            match self.save_group(store, &files[start..start + len], &[], &Vec::new()) {
                Ok(()) => {
                    start += len;
                    len = len.saturating_mul(2);
                }
                Err(ExofsError::NoSpace) if len > 1 => len /= 2,
                Err(ExofsError::NoSpace) => {
                    is_complete = false;
                    start += 1;
                }
                Err(error) => return Err(error),
            }
        }
        if is_complete { Ok(()) } else { Err(ExofsError::NoSpace) }
    }
}

/// True for the list of names of a directory. A file that looks like one is only saved a bit earlier when the disk is full.
fn is_list(store: &Store, frozen: &Frozen) -> bool {
    match frozen.pages.first() {
        Some((0, page)) => page.as_ref().is_some_and(|page| is_directory_list(&page[..])),
        _ => {
            let mut page = [None];
            frozen.kept != 0 && store.read(&frozen.id(), 0, &mut page).is_ok() && page[0].as_ref().is_some_and(|page| is_directory_list(&page[..]))
        }
    }
}

/// True if something has changed since the last save.
pub fn is_needed() -> bool {
    BLOB_CACHE.has_dirty() || attributes::has_changed() || blob_names::has_requests()
}

/// Saves everything that has changed.
///
/// `CommitInProgress` if a save is already running. The thread that saves now and then can ignore it: what is not saved yet
/// stays marked. A caller that promises something to the user (`sync`, `fsync`) must use [`save_and_wait`].
pub fn save_changes() -> ExofsResult<()> {
    let _turn = BUSY.try_lock().ok_or(ExofsError::CommitInProgress)?;
    // Without a disk, files live in memory.
    let Some(store) = store::mounted()? else { return Ok(()) };
    let set = SaveSet::with_the_copies(&store)?;
    set.save(&store)
}

/// Does something with the store that must not happen during a save. `CommitInProgress` if there is one.
pub(super) fn while_nobody_saves(act: impl FnOnce(&Store) -> ExofsResult<()>) -> ExofsResult<()> {
    let _turn = BUSY.try_lock().ok_or(ExofsError::CommitInProgress)?;
    store::mounted()?.map_or(Ok(()), |store| act(&store))
}

/// Same, by the thread that saves now and then: it also makes room in the log, so that who saves next does not have to.
pub fn save_changes_and_tidy() -> ExofsResult<()> {
    save_changes()?;
    let _turn = BUSY.try_lock().ok_or(ExofsError::CommitInProgress)?;
    store::mounted()?.map_or(Ok(()), |store| store.tidy())
}

/// Longest wait for a save already running that does not move a single block any more.
/// As long as it does, however slow the disk is, the wait goes on.
#[cfg(not(test))]
const LONGEST_WAIT_NS: u64 = 60_000_000_000;
#[cfg(test)]
const LONGEST_WAIT_NS: u64 = 1_000_000_000;

/// Saves everything changed before the call; success means it is on the disk.
///
/// If a save is already running, waits for it, then saves what it did not include.
pub fn save_and_wait() -> ExofsResult<()> {
    let mut waited = 0u64;
    let mut progress = store::progress();
    loop {
        match save_changes() {
            Err(ExofsError::CommitInProgress) if waited < LONGEST_WAIT_NS => {
                waited = waited.saturating_add(wait_for_other_task());
                let now = store::progress();
                if now != progress {
                    (progress, waited) = (now, 0);
                }
            }
            result => return result,
        }
    }
}

/// Same, for one that needs room in the memory: what is on the disk may leave it. `false` if it cannot: it is saving itself,
/// it has what others spin for, or the disk does not follow.
pub(crate) fn save_to_make_room() -> bool {
    !BUSY.is_mine() && may_wait() && save_and_wait().is_ok()
}
