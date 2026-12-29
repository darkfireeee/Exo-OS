//! The cache: contents by their number.

use crate::memory::utils::map::{Map, Set};
use alloc::vec::Vec;

use core::ops::Bound::{Excluded, Included, Unbounded};
use core::sync::atomic::{AtomicU64, Ordering};

use super::entry::{changed_pages, BlobEntry, IN_PLACE};
use super::pieces::BlobPieces;
use super::undo::Undo;
use crate::fs::exofs::core::{BlobId, ExofsError, ExofsResult};
use crate::fs::exofs::store::{self, Page, BLOCK};
use crate::scheduler::sync::spinlock::{SpinLock, SpinLockGuard};

/// What a content takes besides its pages.
const ENTRY_BYTES: u64 = 256;

pub(super) struct BlobCacheInner {
    pub map: Map<BlobId, BlobEntry>,
    /// Contents that a save has to write.
    pub unsaved: Set<BlobId>,
    /// Pages of all of them.
    pub(super) held: u64,
    /// Those that cannot leave: not saved, or of pipes and sockets, that exist nowhere else.
    pub stuck: u64,
    /// Blocks that the contents of `unsaved` need on the disk.
    pub cost: u64,
    /// Where to look for the next pages to give up: a content, and a page of it.
    hand: (BlobId, u64),
    pub(super) undo: Undo,
}

/// The pages of a content that cannot leave.
pub(super) fn stuck_pages(id: &BlobId, entry: &BlobEntry) -> u64 {
    if id.is_volatile() { entry.held() } else { entry.dirty_pages() }
}

pub(super) fn cost(id: &BlobId, entry: &BlobEntry) -> u64 {
    if id.is_volatile() { 0 } else { store::blocks_to_write(entry.len as u64, entry.dirty_pages()) }
}

impl BlobCacheInner {
    const fn new() -> Self {
        Self { map: Map::new(), unsaved: Set::new(), held: 0, stuck: 0, cost: 0, hand: (BlobId::ZERO, 0), undo: Undo::new() }
    }

    /// Changes a content, and counts again what it takes.
    pub fn change<T>(&mut self, id: &BlobId, act: impl FnOnce(&mut BlobEntry) -> ExofsResult<T>) -> ExofsResult<T> {
        let entry = self.map.get_mut(id).ok_or(ExofsError::BlobNotFound)?;
        let (held, stuck, cost_before, was_dirty) = (entry.held(), stuck_pages(id, entry), cost(id, entry), entry.dirty);
        entry.was_used = true;
        let result = act(entry);
        self.held = self.held + entry.held() - held;
        self.stuck = self.stuck + stuck_pages(id, entry) - stuck;
        self.cost = self.cost + cost(id, entry) - cost_before;
        if entry.dirty && !was_dirty && !id.is_volatile() {
            self.unsaved.insert(*id);
        } else if !entry.dirty && was_dirty {
            self.unsaved.remove(id);
        }
        result
    }

    pub fn remove(&mut self, id: &BlobId) -> Option<BlobEntry> {
        let entry = self.map.remove(id)?;
        self.held -= entry.held();
        self.stuck -= stuck_pages(id, &entry);
        self.cost -= cost(id, &entry);
        self.unsaved.remove(id);
        Some(entry)
    }

    /// A fault of the kernel may stop this anywhere: the former content is there until the new one is.
    fn insert(&mut self, id: BlobId, entry: BlobEntry) {
        let must_be_saved = entry.dirty && !id.is_volatile();
        self.held += entry.held();
        self.stuck += stuck_pages(&id, &entry);
        self.cost += cost(&id, &entry);
        if must_be_saved {
            self.unsaved.insert(id);
        }
        let Some(mut old) = self.map.insert(id, entry) else { return };
        self.held -= old.held();
        self.stuck -= stuck_pages(&id, &old);
        self.cost -= cost(&id, &old);
        if !must_be_saved {
            self.unsaved.remove(&id);
        }
        if let Some(entry) = self.map.get_mut(&id) {
            entry.takes_the_place_of(&mut old);
        }
    }

    /// These numbers may be damaged: nothing here may stop the kernel because of them ([`Self::check_counts`]).
    fn used(&self) -> u64 {
        self.held.saturating_mul(BLOCK as u64).saturating_add(self.map.len() as u64 * ENTRY_BYTES)
    }

    fn stuck_bytes(&self) -> u64 {
        self.stuck.saturating_mul(BLOCK as u64)
    }

    /// One of these numbers may be damaged. If it is too large to be true, all are counted again: the memory would be full for
    /// ever, without anything in it.
    fn check_counts(&mut self, max: u64) {
        let is_possible = self.stuck <= self.held && self.held <= 2 * (max / BLOCK as u64) && self.cost / 2 <= self.stuck;
        if !is_possible {
            self.count_again();
        }
    }

    /// Makes room for `pages` more: those that the disk has, and that nobody has used for the longest time, leave.
    ///
    /// The hand goes round, and gives a second chance to what was used since its last visit.
    pub fn make_room(&mut self, pages: u64, max: u64) -> ExofsResult<()> {
        let needed = pages * BLOCK as u64;
        if self.used().saturating_add(needed) <= max {
            return Ok(());
        }
        self.check_counts(max);
        if self.stuck_bytes().saturating_add(needed) > max {
            return Err(ExofsError::NoSpace);
        }
        let mut rounds = 0;
        while self.used() + needed > max {
            let (last, from) = self.hand;
            let start = if from == u64::MAX { Excluded(last) } else { Included(last) };
            let Some((&id, _)) = self.map.range((start, Unbounded)).next() else {
                rounds += 1;
                if rounds > 2 {
                    return Err(ExofsError::NoSpace);
                }
                self.hand = (BlobId::ZERO, 0);
                continue;
            };
            let from = if id == last { from } else { 0 };
            let wanted = (self.used() + needed - max).div_ceil(BLOCK as u64);
            let mut next = None;
            let mut is_over = false;
            if let Some(entry) = self.map.get_mut(&id).filter(|_| !id.is_volatile()) {
                let held = entry.held();
                next = entry.give_up(from, wanted);
                self.held -= held - entry.held();
                is_over = next.is_none() && entry.is_only_a_copy() && !core::mem::replace(&mut entry.was_used, false);
            }
            if is_over {
                self.remove(&id);
            }
            self.hand = (id, next.unwrap_or(u64::MAX));
        }
        Ok(())
    }
}

impl BlobCacheInner {
    /// Same, for `pages` that will have to be saved. Whoever writes waits for the disk before nobody can read any more: at most
    /// half of the memory waits for it.
    fn make_room_to_write(&mut self, id: &BlobId, pages: u64, max: u64) -> ExofsResult<()> {
        if !id.is_volatile() && self.stuck_bytes() > max / 2 {
            self.check_counts(max);
            if self.stuck_bytes() > max / 2 {
                return Err(ExofsError::NoSpace);
            }
        }
        self.make_room(pages, max)
    }
}

/// See [`BlobCache::hold`].
pub struct Held<'a> {
    cache: &'a BlobCache,
    id: BlobId,
    pages: (u64, u64),
}

impl Drop for Held<'_> {
    fn drop(&mut self) {
        // It may have been removed, and even made again, meanwhile.
        if let Some(entry) = self.cache.lock().map.get_mut(&self.id) {
            entry.let_go(self.pages);
        }
    }
}

/// The contents of files, folders and pipes, by page.
pub struct BlobCache {
    pub(super) inner: SpinLock<BlobCacheInner>,
    pub(super) max_bytes: AtomicU64,
}

pub static BLOB_CACHE: BlobCache = BlobCache::new_const();

impl BlobCache {
    /// Before the kernel knows how much memory there is.
    const DEFAULT_BYTES: u64 = 256 << 20;

    pub const fn new_const() -> Self {
        Self { inner: SpinLock::new(BlobCacheInner::new()), max_bytes: AtomicU64::new(Self::DEFAULT_BYTES) }
    }

    /// All of them. If a fault of the kernel has stopped somebody in the middle of a change, they are made whole first.
    #[inline(always)]
    pub(super) fn lock(&self) -> SpinLockGuard<'_, BlobCacheInner> {
        let mut inner = self.inner.lock();
        if self.inner.was_cut() {
            self.make_whole(&mut inner);
        }
        inner
    }

    pub(super) fn change<T>(&self, id: &BlobId, act: impl FnOnce(&mut BlobEntry) -> ExofsResult<T>) -> ExofsResult<T> {
        self.lock().change(id, act)
    }

    // ── Read ─────────────────────────────────────────────────────────────────
    //
    // `BlobNotFound` if the content is not here at all, `PagesAbsent` if some of these bytes have to be read from the disk
    // first: `blob_load` does it, and asks again.

    /// A whole content in one piece. For small ones: `NoMemory` if it is too large for that.
    pub fn get(&self, id: &BlobId) -> ExofsResult<Vec<u8>> {
        self.change(id, |entry| entry.read_range(0, entry.len))
    }

    /// The bytes that follow `offset`, `count` at most, or fewer than that: see [`BlobPieces::SIZE`].
    pub fn pieces(&self, id: &BlobId, offset: usize, count: usize) -> ExofsResult<BlobPieces> {
        self.change(id, |entry| BlobPieces::of(entry, offset, count))
    }

    /// Returns the size of a blob without cloning its content.
    pub fn len(&self, id: &BlobId) -> Option<usize> {
        self.lock().map.get(id).map(|entry| entry.len)
    }

    /// Changes with the content, and never comes back. `None` if it is not here.
    pub fn version(&self, id: &BlobId) -> Option<u64> {
        self.lock().map.get(id).map(|entry| entry.version)
    }

    /// Copies only the requested range of a blob.
    pub fn read_at(&self, id: &BlobId, offset: usize, count: usize) -> ExofsResult<Vec<u8>> {
        self.change(id, |entry| entry.read_range(offset, count))
    }

    /// `true` if blob is present in cache.
    pub fn contains(&self, id: &BlobId) -> bool {
        self.lock().map.contains_key(id)
    }

    // ── From the disk ────────────────────────────────────────────────────────

    /// Says that the disk has a content of `len` bytes, of which nothing is read yet. The one that is here is always newer.
    /// `is_right` runs under the lock of the cache, and tells whether this is still true: `false` if not.
    pub fn know(&self, id: BlobId, len: usize, is_right: impl FnOnce() -> bool) -> ExofsResult<bool> {
        let mut inner = self.lock();
        if !inner.map.contains_key(&id) {
            if !is_right() {
                return Ok(false);
            }
            inner.insert(id, BlobEntry::of_the_disk(len));
        }
        Ok(true)
    }

    /// Keeps some pages of a content that is here as long as the answer is: who reads them wants to use them. The others may
    /// leave: a file can be larger than the memory. `None` if the content is not here.
    pub fn hold(&self, id: &BlobId, offset: usize, count: usize) -> ExofsResult<Option<Held<'_>>> {
        let pages = ((offset / BLOCK) as u64, offset.saturating_add(count).div_ceil(BLOCK) as u64);
        match self.lock().map.get_mut(id) {
            Some(entry) => entry.hold(pages).map(|()| Some(Held { cache: self, id: *id, pages })),
            None => Ok(None),
        }
    }

    /// The first pages of `[offset, offset + count)` that have to be read: the first one, and how many in a row.
    pub fn absent(&self, id: &BlobId, offset: usize, count: usize) -> Option<(u64, u64)> {
        let end = offset.saturating_add(count).div_ceil(BLOCK) as u64;
        self.lock().map.get(id)?.absent((offset / BLOCK) as u64, end)
    }


    /// Gives pages that were read from the disk, from the page `first` on. `is_right`: see [`Self::know`].
    pub fn give_pages(&self, id: &BlobId, first: u64, pages: Vec<Option<Page>>, is_right: impl FnOnce() -> bool) -> ExofsResult<()> {
        let mut inner = self.lock();
        inner.make_room(pages.len() as u64, self.max_bytes())?;
        if !is_right() {
            return Ok(());
        }
        match inner.change(id, |entry| {
            (first..).zip(pages).for_each(|(index, page)| entry.give(index, page));
            Ok(())
        }) {
            // It has left meanwhile: who wants it asks again.
            Err(ExofsError::BlobNotFound) => Ok(()),
            result => result,
        }
    }

    // ── Write ────────────────────────────────────────────────────────────────

    /// A content that is never saved: of a pipe, a socket, an `eventfd`…
    pub fn insert(&self, id: BlobId, data: Vec<u8>) -> ExofsResult<()> {
        self.insert_with(id, &data, false)
    }

    /// Inserts a blob unless the cache already has it: the content in the cache is always
    /// the most recent one. `up_to_date` runs under the cache lock and tells whether
    /// `data` is still right. Returns `false`, without any change, if it is not.
    pub fn insert_if_absent(&self, id: BlobId, data: Vec<u8>, dirty: bool, up_to_date: impl FnOnce() -> bool) -> ExofsResult<bool> {
        let entry = BlobEntry::new(&data, dirty)?;
        let mut inner = self.lock();
        if inner.map.contains_key(&id) {
            return Ok(true);
        }
        if !up_to_date() {
            return Ok(false);
        }
        inner.make_room(entry.held(), self.max_bytes())?;
        inner.insert(id, entry);
        Ok(true)
    }

    /// Inserts or updates a blob that still has to be saved, in one step: a save
    /// running at the same time never sees the new content marked as clean.
    pub fn insert_dirty(&self, id: BlobId, data: Vec<u8>) -> ExofsResult<()> {
        self.insert_with(id, &data, true)
    }

    fn insert_with(&self, id: BlobId, data: &[u8], dirty: bool) -> ExofsResult<()> {
        // Built first: nothing changes if the memory is missing.
        let entry = BlobEntry::new(data, dirty)?;
        let mut inner = self.lock();
        inner.make_room(entry.held(), self.max_bytes())?;
        inner.insert(id, entry);
        Ok(())
    }

    /// Writes a range into a blob, that must be here.
    pub fn write_at(&self, id: BlobId, offset: usize, bytes: &[u8]) -> ExofsResult<usize> {
        self.write_at_if(id, offset, bytes, |_| true).map(|written| written.unwrap_or(0))
    }

    /// [`Self::write_at`] if `is_right` accepts the length that the blob has at this instant, otherwise `None`.
    pub fn write_at_if(&self, id: BlobId, offset: usize, bytes: &[u8], is_right: impl FnOnce(usize) -> bool) -> ExofsResult<Option<usize>> {
        if bytes.is_empty() {
            return Ok(Some(0));
        }
        let end = offset.checked_add(bytes.len()).ok_or(ExofsError::NoSpace)?;
        let pages = (bytes.len() / BLOCK + 2) as u64;
        if bytes.len() <= IN_PLACE {
            let mut inner = self.lock();
            inner.make_room_to_write(&id, pages, self.max_bytes())?;
            return inner.change(&id, |entry| {
                if !is_right(entry.len) {
                    return Ok(None);
                }
                entry.write_in_place(offset, bytes).map(|()| Some(bytes.len()))
            });
        }
        // The bytes are copied without the lock: other files are used meanwhile. If this one changes, start again.
        loop {
            let (version, partial) = self.change(&id, |entry| Ok((entry.version, entry.partial_pages(offset, end)?)))?;
            let changed = changed_pages(partial, offset, bytes)?;
            let mut inner = self.lock();
            inner.make_room_to_write(&id, pages, self.max_bytes())?;
            if inner.map.get(&id).is_none_or(|entry| entry.version != version) {
                continue;
            }
            return inner.change(&id, |entry| {
                Ok(is_right(entry.len).then(|| {
                    entry.install(offset, end, changed);
                    bytes.len()
                }))
            });
        }
    }

    /// Changes the size of a blob: what is added is zeros.
    pub fn resize(&self, id: BlobId, len: usize) -> ExofsResult<()> {
        self.change(&id, |entry| entry.resize(len))
    }

    /// Forgets a content, whether it was saved or not.
    pub fn invalidate(&self, id: &BlobId) {
        self.lock().remove(id);
    }

    // ── How much ─────────────────────────────────────────────────────────────

    pub fn used_bytes(&self) -> u64 {
        self.lock().used()
    }

    pub fn n_entries(&self) -> usize {
        self.lock().map.len()
    }

    pub fn max_bytes(&self) -> u64 {
        self.max_bytes.load(Ordering::Relaxed)
    }

    /// Leaves most of the memory of the machine to the programs: nothing takes pages back
    /// from the cache when memory runs out.
    pub fn limit_to_memory(&self, total_bytes: u64) {
        self.max_bytes.store(total_bytes / 4, Ordering::Relaxed);
    }

    /// As if memory was missing for a long time: all that the disk has leaves.
    #[cfg(test)]
    pub fn forget_what_is_saved(&self) {
        let mut inner = self.lock();
        let ids: Vec<BlobId> = inner.map.iter().filter(|(id, entry)| !entry.dirty && !entry.is_held() && !id.is_volatile()).map(|(id, _)| *id).collect();
        ids.iter().for_each(|id| drop(inner.remove(id)));
    }

    /// As after a start: nothing is here. What was not saved is lost.
    #[cfg(test)]
    pub fn forget_everything(&self) {
        *self.lock() = BlobCacheInner::new();
    }
}
