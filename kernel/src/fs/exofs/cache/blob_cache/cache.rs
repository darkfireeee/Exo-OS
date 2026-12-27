//! The cache: contents by their number.

use alloc::collections::BTreeMap;
use alloc::sync::Arc;
use alloc::vec::Vec;

use core::sync::atomic::{AtomicU64, Ordering};

use super::super::cache_eviction::{EvictionAlgorithm, EvictionPolicy};
use super::super::cache_stats::CACHE_STATS;
use crate::fs::exofs::core::{BlobId, ExofsError, ExofsResult};
use crate::scheduler::sync::spinlock::SpinLock;

// ─────────────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
use crate::fs::exofs::test_support::TestUnwrapExt;
use super::entry::{BLOB_CACHE_MAX_BYTES, BlobEntry, changed_pages};
use super::snapshot::{BlobPageWriter, BlobPieces, BlobSnapshot};

// ─────────────────────────────────────────────────────────────────────────────
// BlobCacheInner
// ─────────────────────────────────────────────────────────────────────────────

pub(super) struct BlobCacheInner {
    pub(super) map: BTreeMap<BlobId, BlobEntry>,
    pub(super) eviction: EvictionPolicy,
    pub(super) used: u64,
}

impl BlobCacheInner {
    pub(super) const fn new() -> Self {
        Self {
            map: BTreeMap::new(),
            eviction: EvictionPolicy::new(EvictionAlgorithm::Arc),
            used: 0,
        }
    }

    fn evict_to_fit(&mut self, needed: u64, max_bytes: u64) -> ExofsResult<()> {
        self.evict_to_fit_except(needed, max_bytes, None)
    }

    fn evict_to_fit_except(
        &mut self,
        needed: u64,
        max_bytes: u64,
        protected: Option<BlobId>,
    ) -> ExofsResult<()> {
        if self.used.saturating_add(needed) <= max_bytes {
            return Ok(());
        }
        // Coldest first. The search goes on past the entries that must stay, however many
        // they are: unsaved content, and open pipes or sockets, which exist nowhere else.
        for id in self.eviction.pick_eviction_candidates(self.map.len()) {
            let stays = protected == Some(id)
                || id.is_volatile()
                || self.map.get(&id).is_some_and(|e| e.dirty);
            if stays {
                continue;
            }
            if let Some(e) = self.map.remove(&id) {
                let sz = e.len();
                self.eviction.remove(&id);
                self.used = self.used.saturating_sub(sz);
                CACHE_STATS.record_eviction(sz);
            }
            if self.used.saturating_add(needed) <= max_bytes {
                return Ok(());
            }
        }
        Err(ExofsError::NoSpace)
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// BlobCache
// ─────────────────────────────────────────────────────────────────────────────

/// Raw blob cache with eviction and statistics.
pub struct BlobCache {
    pub(super) inner: SpinLock<BlobCacheInner>,
    pub(super) hits: AtomicU64,
    pub(super) misses: AtomicU64,
    pub(super) max_bytes: AtomicU64,
}

pub static BLOB_CACHE: BlobCache = BlobCache::new_const();

impl BlobCache {
    pub const fn new_const() -> Self {
        Self {
            inner: SpinLock::new(BlobCacheInner::new()),
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
            max_bytes: AtomicU64::new(BLOB_CACHE_MAX_BYTES),
        }
    }

    // ── Read ─────────────────────────────────────────────────────────────────

    /// Returns a shared snapshot of blob data, or `None` if absent or too large for one
    /// allocation. [`Self::get_checked`] tells the two apart.
    pub fn get(&self, id: &BlobId) -> Option<Arc<[u8]>> {
        self.get_checked(id).ok().flatten()
    }

    /// Returns a shared snapshot of blob data, `None` if absent.
    pub fn get_checked(&self, id: &BlobId) -> ExofsResult<Option<Arc<[u8]>>> {
        let mut inner = self.inner.lock();
        let now = crate::arch::time::read_ticks();
        let snapshot = {
            let entry = match inner.map.get_mut(id) {
                Some(entry) => entry,
                None => {
                    self.misses.fetch_add(1, Ordering::Relaxed);
                    CACHE_STATS.record_miss();
                    return Ok(None);
                }
            };
            entry.touch(now);
            entry.materialize_snapshot()?
        };

        inner.eviction.touch(id);
        self.hits.fetch_add(1, Ordering::Relaxed);
        CACHE_STATS.record_hit();
        Ok(Some(snapshot))
    }

    /// Frozen content of a blob, without copying it; `None` if absent.
    pub fn freeze(&self, id: &BlobId) -> ExofsResult<Option<BlobSnapshot>> {
        self.inner.lock().map.get(id).map(|entry| BlobSnapshot::of(*id, entry)).transpose()
    }

    /// The bytes that follow `offset`, `count` at most, or fewer than that: see [`BlobPieces::SIZE`]. `None` if the
    /// blob is absent.
    pub fn pieces(&self, id: &BlobId, offset: usize, count: usize) -> Option<BlobPieces> {
        let mut inner = self.inner.lock();
        let entry = inner.map.get_mut(id)?;
        entry.touch(crate::arch::time::read_ticks());
        let pieces = BlobPieces::of(entry, offset, count);
        inner.eviction.touch(id);
        drop(inner);
        self.hits.fetch_add(1, Ordering::Relaxed);
        CACHE_STATS.record_hit();
        Some(pieces)
    }

    /// Returns the size of a blob without cloning its content.
    pub fn len(&self, id: &BlobId) -> Option<usize> {
        self.inner.lock().map.get(id).map(|e| e.len)
    }

    /// True if a cached blob starts with these bytes (a few, and not all zero). Does not
    /// count as an access: looking at every blob must not change which ones leave first.
    pub fn starts_with(&self, id: &BlobId, prefix: &[u8]) -> bool {
        let inner = self.inner.lock();
        let Some(entry) = inner.map.get(id).filter(|e| e.len >= prefix.len()) else {
            return false;
        };
        matches!(entry.pages.first(), Some(Some(page)) if page.starts_with(prefix))
    }

    /// Copies only the requested range of a blob.
    pub fn read_at(&self, id: &BlobId, offset: usize, count: usize) -> ExofsResult<Vec<u8>> {
        if count == 0 {
            return Ok(Vec::new());
        }

        let mut inner = self.inner.lock();
        let now = crate::arch::time::read_ticks();
        let out = {
            let entry = match inner.map.get_mut(id) {
                Some(entry) => entry,
                None => {
                    self.misses.fetch_add(1, Ordering::Relaxed);
                    CACHE_STATS.record_miss();
                    return Err(ExofsError::BlobNotFound);
                }
            };

            entry.touch(now);
            entry.read_range(offset, count)?
        };

        inner.eviction.touch(id);
        self.hits.fetch_add(1, Ordering::Relaxed);
        CACHE_STATS.record_hit();
        Ok(out)
    }

    /// `true` if blob is present in cache.
    pub fn contains(&self, id: &BlobId) -> bool {
        self.inner.lock().map.contains_key(id)
    }

    // ── Write ────────────────────────────────────────────────────────────────

    /// Inserts or updates a blob in the cache and leaves it clean (content read
    /// from disk). For new content, use `insert_dirty`.
    #[track_caller]
    pub fn insert(&self, id: BlobId, data: Vec<u8>) -> ExofsResult<()> {
        self.insert_with(id, data, false)
    }

    /// Inserts a blob unless the cache already has it: the content in the cache is always
    /// the most recent one. `up_to_date` runs under the cache lock and tells whether
    /// `data` is still right. Returns `false`, without any change, if it is not.
    pub fn insert_if_absent(
        &self,
        id: BlobId,
        data: Vec<u8>,
        dirty: bool,
        up_to_date: impl FnOnce() -> bool,
    ) -> ExofsResult<bool> {
        let mut inner = self.inner.lock();
        if inner.map.contains_key(&id) {
            return Ok(true);
        }
        if !up_to_date() {
            return Ok(false);
        }
        Self::insert_locked(&mut inner, self.max_bytes(), id, data, dirty)?;
        Ok(true)
    }

    /// Same as [`Self::insert_if_absent`] for content read from the disk page by page.
    pub fn insert_pages_if_absent(
        &self,
        id: BlobId,
        content: BlobPageWriter,
        up_to_date: impl FnOnce() -> bool,
    ) -> ExofsResult<bool> {
        let entry = content.into_entry(crate::arch::time::read_ticks())?;
        let mut inner = self.inner.lock();
        if inner.map.contains_key(&id) {
            return Ok(true);
        }
        if !up_to_date() {
            return Ok(false);
        }
        Self::insert_entry_locked(&mut inner, self.max_bytes(), id, entry)?;
        Ok(true)
    }

    /// Inserts or updates a blob that still has to be saved, in one step: a save
    /// running at the same time never sees the new content marked as clean.
    #[track_caller]
    pub fn insert_dirty(&self, id: BlobId, data: Vec<u8>) -> ExofsResult<()> {
        self.insert_with(id, data, true)
    }

    fn insert_with(&self, id: BlobId, data: Vec<u8>, dirty: bool) -> ExofsResult<()> {
        Self::insert_locked(&mut self.inner.lock(), self.max_bytes(), id, data, dirty)
    }

    fn insert_locked(
        inner: &mut BlobCacheInner,
        max: u64,
        id: BlobId,
        data: Vec<u8>,
        dirty: bool,
    ) -> ExofsResult<()> {
        let now = crate::arch::time::read_ticks();
        // Built first: nothing changes if the memory is missing.
        let mut entry = BlobEntry::new(data, now)?;
        entry.dirty = dirty;
        Self::insert_entry_locked(inner, max, id, entry)
    }

    fn insert_entry_locked(
        inner: &mut BlobCacheInner,
        max: u64,
        id: BlobId,
        entry: BlobEntry,
    ) -> ExofsResult<()> {
        let size = entry.len();
        let dirty = entry.dirty;
        let now = entry.last_accessed;

        // If already present, update.
        if inner.map.contains_key(&id) {
            let old_size = inner.map[&id].len();
            inner.used = inner.used.saturating_sub(old_size);
            inner.eviction.remove(&id);
            let existing = inner.map.get_mut(&id).ok_or(ExofsError::InternalError)?;
            *existing = entry;
            existing.touch(now);
            inner.used = inner.used.saturating_add(size);
            inner.eviction.insert(id, size)?;
            CACHE_STATS.record_insert(size);
            if dirty {
                CACHE_STATS.record_dirty_add(size);
            }
            return Ok(());
        }

        // OOM-02: reserve before insertion.
        inner.evict_to_fit(size, max)?;

        inner.map.insert(id, entry);
        inner.eviction.insert(id, size)?;
        inner.used = inner.used.saturating_add(size);
        CACHE_STATS.record_insert(size);
        if dirty {
            CACHE_STATS.record_dirty_add(size);
        }
        Ok(())
    }

    /// Writes a range into a blob without cloning the entire existing blob.
    ///
    /// `BlobNotFound` if the blob is not in the cache: it may be on the disk, and creating
    /// it here would lose the rest of its content. See `blob_load::write_at`.
    #[track_caller]
    pub fn write_at(&self, id: BlobId, offset: usize, bytes: &[u8]) -> ExofsResult<usize> {
        self.write_at_if(id, offset, bytes, |_| true).map(|written| written.unwrap_or(0))
    }

    /// [`Self::write_at`] if `is_right` accepts the length that the blob has at this instant, otherwise `None`.
    #[track_caller]
    pub fn write_at_if(
        &self,
        id: BlobId,
        offset: usize,
        bytes: &[u8],
        is_right: impl FnOnce(usize) -> bool,
    ) -> ExofsResult<Option<usize>> {
        if bytes.is_empty() {
            return Ok(Some(0));
        }

        let end = offset.checked_add(bytes.len()).ok_or(ExofsError::NoSpace)?;
        let now = crate::arch::time::read_ticks();
        let max = self.max_bytes();
        // The bytes are copied without the lock: other files are used meanwhile. If this one changes, start again.
        let (mut inner, changed) = loop {
            let (version, kept) = {
                let inner = self.inner.lock();
                let entry = inner.map.get(&id).ok_or(ExofsError::BlobNotFound)?;
                (entry.version, entry.kept_pages(offset, end))
            };
            let changed = changed_pages(kept, offset, bytes)?;
            let inner = self.inner.lock();
            if inner.map.get(&id).is_some_and(|entry| entry.version == version) {
                break (inner, changed);
            }
        };

        let old_size = inner
            .map
            .get(&id)
            .map(|e| e.len())
            .ok_or(ExofsError::BlobNotFound)?;
        if !is_right(old_size as usize) {
            return Ok(None);
        }
        let new_size = (end as u64).max(old_size);
        let growth = new_size.saturating_sub(old_size);
        if growth > 0 {
            inner.evict_to_fit_except(growth, max, Some(id))?;
        }

        let was_dirty;
        {
            let entry = inner.map.get_mut(&id).ok_or(ExofsError::InternalError)?;
            was_dirty = entry.dirty;
            entry.install(offset, end, changed)?;
            entry.dirty = true;
            entry.touch(now);
        }
        inner.eviction.remove(&id);

        let final_size = inner
            .map
            .get(&id)
            .map(|e| e.len() as u64)
            .ok_or(ExofsError::InternalError)?;
        inner.used = inner
            .used
            .saturating_sub(old_size)
            .saturating_add(final_size);
        inner.eviction.insert(id, final_size)?;
        let dirty_delta = if was_dirty {
            final_size.saturating_sub(old_size)
        } else {
            final_size
        };
        if dirty_delta > 0 {
            CACHE_STATS.record_dirty_add(dirty_delta);
        }
        CACHE_STATS.record_insert(final_size);
        Ok(Some(bytes.len()))
    }

    /// Resizes a blob without materializing its content into a contiguous block.
    pub fn resize(&self, id: BlobId, new_len: usize) -> ExofsResult<()> {
        let now = crate::arch::time::read_ticks();
        let max = self.max_bytes();
        let mut inner = self.inner.lock();

        let old_size = inner
            .map
            .get(&id)
            .map(|entry| entry.len())
            .ok_or(ExofsError::BlobNotFound)?;
        let new_size = new_len as u64;
        let growth = new_size.saturating_sub(old_size);
        if growth > 0 {
            inner.evict_to_fit_except(growth, max, Some(id))?;
        }

        let was_dirty;
        {
            let entry = inner.map.get_mut(&id).ok_or(ExofsError::BlobNotFound)?;
            was_dirty = entry.dirty;
            entry.resize(new_len)?;
            entry.dirty = true;
            entry.touch(now);
        }
        inner.eviction.remove(&id);

        inner.used = inner.used.saturating_sub(old_size).saturating_add(new_size);
        inner.eviction.insert(id, new_size)?;
        let dirty_delta = if was_dirty {
            new_size.saturating_sub(old_size)
        } else {
            new_size
        };
        if dirty_delta > 0 {
            CACHE_STATS.record_dirty_add(dirty_delta);
        }
        CACHE_STATS.record_insert(new_size);
        Ok(())
    }

    /// Invalidates (removes) an entry from the cache.
    pub fn invalidate(&self, id: &BlobId) {
        let mut inner = self.inner.lock();
        if let Some(e) = inner.map.remove(id) {
            let sz = e.len();
            inner.eviction.remove(id);
            inner.used = inner.used.saturating_sub(sz);
            CACHE_STATS.record_invalidation(sz);
        }
    }

    /// Freezes one blob, `None` if it is not in the cache.
    pub fn snapshot(&self, id: &BlobId) -> ExofsResult<Option<BlobSnapshot>> {
        let inner = self.inner.lock();
        inner.map.get(id).map(|e| BlobSnapshot::of(*id, e)).transpose()
    }
}
