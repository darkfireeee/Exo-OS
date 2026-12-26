//! What files were before a command changed them: a person gets them back when it was an attack.
//!
//! `exo_shield` holds a program that spoils files after a few of them. Those few are here, with their owner and their levels, as
//! long as the command lasts. In memory: a copy on the disk of each file that is opened would cost as much as the change. Only
//! those that are lost go there, with the save that would write down what they have become (`on_disk.rs`). A file that was opened and not changed leaves at once. One that was changed stays, whatever it looks like now: a picture
//! that has become another noise is lost too, and nothing tells it.

use alloc::vec::Vec;
use core::sync::atomic::{AtomicUsize, Ordering};

use super::stories::{read_file, size_of_file};
use crate::syscall::fs_bridge::removable::is_on_a_stick;
use crate::fs::exofs::cache::BLOB_CACHE;
use crate::fs::exofs::core::types::BlobId;
use crate::fs::exofs::syscall::attributes::{self, Attributes};
use crate::scheduler::sync::spinlock::SpinLock;

/// A larger file is not kept.
const LARGEST: usize = 4 << 20;
/// A stick is slow.
const LARGEST_ON_A_STICK: usize = 1 << 20;
const FOR_ONE_STORY: usize = 16 << 20;
const FOR_ALL: usize = 64 << 20;
const FILES: usize = 512;

static USED: AtomicUsize = AtomicUsize::new(0);

pub(super) struct Before {
    pub path: Vec<u8>,
    pub blob: BlobId,
    pub rights: Option<Attributes>,
    pub bytes: Vec<u8>,
    /// Spoiled, emptied or removed: the last one to leave.
    pub is_lost: bool,
    /// What the same command has put in its place.
    pub theirs: Option<BlobId>,
    /// Somebody else has written there since: that is not lost either.
    pub is_newer: bool,
    /// Where it is on the disk.
    pub saved: Option<BlobId>,
}

impl Before {
    /// Read again from the disk.
    pub fn from_disk(path: Vec<u8>, blob: BlobId, rights: Option<Attributes>, bytes: Vec<u8>, theirs: Option<BlobId>, is_newer: bool, saved: BlobId) -> Self {
        USED.fetch_add(bytes.len(), Ordering::Relaxed);
        Self { path, blob, rights, bytes, is_lost: true, theirs, is_newer, saved: Some(saved) }
    }
}

impl Drop for Before {
    fn drop(&mut self) {
        USED.fetch_sub(self.bytes.len(), Ordering::Relaxed);
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Given {
    pub back: u32,
    /// Something else has their place, or there is no room any more.
    pub not: u32,
}

#[derive(Default)]
pub struct Kept(SpinLock<Vec<Before>>);

impl Kept {
    pub const fn new() -> Self {
        Self(SpinLock::new(Vec::new()))
    }

    pub(super) fn from_disk(files: Vec<Before>) -> Self {
        Self(SpinLock::new(files))
    }

    pub(super) fn with_all<T>(&self, act: impl FnOnce(&mut Vec<Before>) -> T) -> T {
        act(&mut self.0.lock())
    }

    /// Somebody else writes at this path. `true`: one of these files was there.
    pub fn is_written_by_another(&self, path: &[u8]) -> bool {
        let mut is_there = false;
        self.0.lock().iter_mut().filter(|before| before.path == path && !before.is_newer).for_each(|before| {
            before.is_newer = true;
            is_there = true;
        });
        is_there
    }

    /// The command has put `blob` at this path.
    pub fn has_put(&self, path: &[u8], blob: &BlobId) {
        self.0.lock().iter_mut().filter(|before| before.path == path && before.blob != *blob).for_each(|before| before.theirs = Some(*blob));
    }

    /// `path` is about to change. `reads_the_disk`: whoever removes a whole folder does not wait for its content.
    pub fn keep(&self, path: &[u8], blob: &BlobId, reads_the_disk: bool) {
        let largest = if is_on_a_stick(blob) { LARGEST_ON_A_STICK } else { LARGEST };
        let Some(size) = size_of_file(blob).filter(|&size| (1..=largest).contains(&size)) else { return };
        let is_known = |before: &Before| before.blob == *blob || before.path == path;
        if self.0.lock().iter().any(is_known) || !reads_the_disk && !BLOB_CACHE.contains(blob) || !self.make_room(size) {
            return;
        }
        let Some(before) = Self::copy(path, blob, size) else { return };
        let mut kept = self.0.lock();
        if kept.try_reserve(1).is_ok() {
            kept.push(before);
        }
    }

    fn copy(path: &[u8], blob: &BlobId, size: usize) -> Option<Before> {
        let own_path = copy_bytes(path)?;
        let bytes = read_file(blob, 0, size)?;
        USED.fetch_add(bytes.len(), Ordering::Relaxed);
        Some(Before { path: own_path, blob: *blob, rights: attributes::get(blob), bytes, is_lost: false, theirs: None, is_newer: false, saved: None })
    }

    /// Files that nothing bad is known of leave first, the largest one before the others: nobody uses up the room with a few of
    /// them, and spoils small ones after that.
    fn make_room(&self, size: usize) -> bool {
        let mut kept = self.0.lock();
        loop {
            if kept.len() >= FILES {
                // The first one that nothing bad is known of.
                let Some(oldest) = kept.iter().position(|before| !before.is_lost) else { return false };
                drop(kept.remove(oldest));
                continue;
            }
            let own: usize = kept.iter().map(|before| before.bytes.len()).sum();
            if own + size <= FOR_ONE_STORY && USED.load(Ordering::Relaxed) + size <= FOR_ALL {
                return true;
            }
            let largest = (0..kept.len()).filter(|&i| !kept[i].is_lost).max_by_key(|&i| kept[i].bytes.len());
            match largest.filter(|&i| kept[i].bytes.len() >= size) {
                Some(place) => drop(kept.swap_remove(place)),
                None => return false,
            }
        }
    }

    pub fn is_lost(&self, blob: &BlobId) {
        self.0.lock().iter_mut().filter(|before| before.blob == *blob).for_each(|before| before.is_lost = true);
    }

    /// Nobody has it open any more, and nothing bad is known of it. If nobody has written in it, it leaves.
    pub fn is_well(&self, blob: &BlobId) {
        if is_on_a_stick(blob) {
            // Nothing exact tells whether it has changed.
            return;
        }
        let now = attributes::get(blob).map(|rights| rights.modified);
        let size = size_of_file(blob);
        let is_same = |before: &Before| before.rights.map(|rights| rights.modified) == now && size == Some(before.bytes.len());
        self.0.lock().retain(|before| before.blob != *blob || before.is_lost || !is_same(before));
    }

    /// The file has another number from now on.
    pub fn has_moved(&self, old: &BlobId, new: &BlobId) {
        self.0.lock().iter_mut().filter(|before| before.blob == *old).for_each(|before| before.blob = *new);
    }

    pub fn forget(&self) {
        self.0.lock().clear();
    }

    /// Puts back all that has changed, where it was. `is_theirs`: a file that the attack has made, that nobody will miss.
    ///
    /// Each copy stays until its file is back: a save may come in between, and then the power may go. One that cannot come back
    /// stays too, and a person may try again.
    pub fn give_back(&self, is_theirs: impl Fn(&BlobId) -> bool) -> Given {
        use crate::syscall::fs_bridge::path_ops::{give_back, give_back_beside};
        let mut given = Given::default();
        let mut place = 0;
        while let Some(before) = self.copy_of(place) {
            let Before { path, blob, rights, bytes, theirs, is_newer, .. } = &before;
            let content = || copy_bytes(bytes);
            let is_theirs = |blob: &BlobId| *theirs == Some(*blob) || is_theirs(blob);
            let in_its_place = content().filter(|_| !is_newer).and_then(|bytes| give_back(path, blob, *rights, bytes, is_theirs).ok());
            // Something else is there, or its folder is a file now.
            let result = in_its_place.or_else(|| content().and_then(|bytes| give_back_beside(path, *rights, bytes).ok()));
            match result {
                Some(is_changed) => {
                    given.back += u32::from(is_changed);
                    self.0.lock().retain(|kept| kept.path != *path || kept.blob != *blob);
                    #[cfg(test)]
                    if let Some(act) = *tests::AFTER_EACH_FILE.lock() {
                        act();
                    }
                }
                None => {
                    given.not += 1;
                    place += 1;
                }
            }
        }
        given
    }

    fn copy_of(&self, place: usize) -> Option<Before> {
        let kept = self.0.lock();
        let before = kept.get(place)?;
        let (path, bytes) = (copy_bytes(&before.path)?, copy_bytes(&before.bytes)?);
        USED.fetch_add(bytes.len(), Ordering::Relaxed);
        Some(Before { path, bytes, ..*before })
    }
}

fn copy_bytes(bytes: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    out.try_reserve_exact(bytes.len()).ok()?;
    out.extend_from_slice(bytes);
    Some(out)
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// What happens between two files that come back.
    pub static AFTER_EACH_FILE: SpinLock<Option<fn()>> = SpinLock::new(None);

    fn before(number: u8, size: usize, is_lost: bool) -> Before {
        USED.fetch_add(size, Ordering::Relaxed);
        Before { path: alloc::vec![b'/', number], blob: BlobId([number; 32]), rights: None, bytes: alloc::vec![number; size], is_lost, theirs: None, is_newer: false, saved: None }
    }

    #[test]
    fn open_files_leave_before_those_that_are_lost() {
        let start = USED.load(Ordering::Relaxed);
        let kept = Kept::new();
        *kept.0.lock() = (1..=4).map(|number| before(number, LARGEST, number == 2)).collect();
        // Full, and most of it by files that are only open.
        assert!(kept.make_room(1000));
        assert_eq!(kept.0.lock().iter().filter(|before| before.is_lost).count(), 1);
        assert_eq!(kept.0.lock().len(), 3);
        // Of files that are lost, none leaves.
        kept.0.lock().iter_mut().for_each(|before| before.is_lost = true);
        kept.0.lock().push(before(9, LARGEST, true));
        assert!(!kept.make_room(1000));
        assert_eq!(kept.0.lock().len(), 4);
        kept.forget();
        assert_eq!(USED.load(Ordering::Relaxed), start);
    }

    #[test]
    fn only_a_file_that_has_not_changed_leaves() {
        let kept = Kept::new();
        *kept.0.lock() = [before(0xA1, 10, false), before(0xA2, 10, false), before(0xA4, 10, false)].into();
        BLOB_CACHE.insert_dirty(BlobId([0xA1; 32]), alloc::vec![0; 10]).unwrap();
        BLOB_CACHE.insert_dirty(BlobId([0xA3; 32]), alloc::vec![0; 10]).unwrap();
        BLOB_CACHE.insert_dirty(BlobId([0xA4; 32]), alloc::vec![0; 11]).unwrap();
        kept.has_moved(&BlobId([0xA2; 32]), &BlobId([0xA3; 32]));
        kept.is_lost(&BlobId([0xA3; 32]));
        [0xA1, 0xA2, 0xA3, 0xA4].iter().for_each(|&number| kept.is_well(&BlobId([number; 32])));
        assert_eq!(kept.0.lock().iter().map(|before| before.path[1]).collect::<Vec<_>>(), [0xA2, 0xA4]);
        [0xA1, 0xA3, 0xA4].iter().for_each(|&number| BLOB_CACHE.invalidate(&BlobId([number; 32])));
    }

    #[test]
    fn many_small_files_leave_one_after_the_other() {
        let kept = Kept::new();
        *kept.0.lock() = (0..FILES).map(|i| before(i as u8, 1, i == 0)).collect();
        assert!(kept.make_room(1));
        let kept = kept.0.lock();
        assert_eq!((kept.len(), kept[0].is_lost, kept[1].path[1]), (FILES - 1, true, 2));
    }
}
