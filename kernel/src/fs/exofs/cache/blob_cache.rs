//! blob_cache.rs — ExoFS raw blob cache (no_std).
//!
//! `BlobCache`: LRU/ARC cache of blob data indexed by `BlobId`.
//! `BLOB_CACHE`: static global instance.
//! Rules: OOM-02, ARITH-02, RECUR-01.

extern crate alloc;
use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::sync::Arc;
use alloc::vec::Vec;

use core::sync::atomic::{AtomicU64, Ordering};

use super::cache_eviction::{EvictionAlgorithm, EvictionPolicy};
use super::cache_stats::CACHE_STATS;
use crate::fs::exofs::core::{BlobId, ExofsError, ExofsResult};
use crate::scheduler::sync::spinlock::SpinLock;

// ─────────────────────────────────────────────────────────────────────────────
// Constants
// ─────────────────────────────────────────────────────────────────────────────

const BLOB_CACHE_MAX_BYTES: u64 = 256 * 1024 * 1024;
const BLOB_ALLOC_PAGE_BYTES: usize = 4096;
const ARC_HEADER_BYTES: usize = core::mem::size_of::<usize>() * 2;
const BLOB_PAGE_SIZE: usize = BLOB_ALLOC_PAGE_BYTES - ARC_HEADER_BYTES;

/// Source of content versions. Every change of a blob takes the next number, so
/// two versions of the same blob can always be ordered (within one boot).
static NEXT_VERSION: AtomicU64 = AtomicU64::new(1);

/// Takes a content version newer than every version handed out so far.
pub(crate) fn next_content_version() -> u64 {
    NEXT_VERSION.fetch_add(1, Ordering::Relaxed)
}

// ─────────────────────────────────────────────────────────────────────────────
// BlobEntry
// ─────────────────────────────────────────────────────────────────────────────

/// Entry in the blob cache.
struct BlobEntry {
    /// Blob data, split into pages whose total allocation including
    /// the Arc header fits in 4 KiB.
    pages: Vec<Option<Arc<[u8; BLOB_PAGE_SIZE]>>>,
    /// Shared contiguous snapshot for full reads via `get()`.
    snapshot: Option<Arc<[u8]>>,
    /// Logical size of the blob.
    len: usize,
    /// `true` if entry was modified and not yet written to disk.
    dirty: bool,
    /// Changes with every modification of the content.
    version: u64,
    /// Last access ticks.
    last_accessed: u64,
    /// Number of accesses.
    access_count: u64,
}

impl BlobEntry {
    fn new(data: Vec<u8>, now: u64) -> ExofsResult<Self> {
        let len = data.len();
        let mut entry = Self {
            pages: Vec::new(),
            snapshot: None,
            len,
            dirty: false,
            version: next_content_version(),
            last_accessed: now,
            access_count: 1,
        };
        if len != 0 {
            let page_count = len.saturating_add(BLOB_PAGE_SIZE - 1) / BLOB_PAGE_SIZE;
            entry
                .pages
                .try_reserve(page_count)
                .map_err(|_| ExofsError::NoMemory)?;
            let mut offset = 0usize;
            while offset < len {
                let n = (len - offset).min(BLOB_PAGE_SIZE);
                entry
                    .pages
                    .push(Self::page_from_slice(&data[offset..offset + n])?);
                offset = offset.wrapping_add(n);
            }
        }
        Ok(entry)
    }

    fn is_zero_slice(data: &[u8]) -> bool {
        let mut i = 0usize;
        while i < data.len() {
            if data[i] != 0 {
                return false;
            }
            i = i.wrapping_add(1);
        }
        true
    }

    fn page_from_slice(data: &[u8]) -> ExofsResult<Option<Arc<[u8; BLOB_PAGE_SIZE]>>> {
        if Self::is_zero_slice(data) {
            return Ok(None);
        }
        let mut page = Arc::new([0u8; BLOB_PAGE_SIZE]);
        Arc::get_mut(&mut page).ok_or(ExofsError::InternalError)?[..data.len()]
            .copy_from_slice(data);
        Ok(Some(page))
    }

    fn touch(&mut self, now: u64) {
        self.last_accessed = now;
        self.access_count = self.access_count.wrapping_add(1);
    }

    fn len(&self) -> u64 {
        self.len as u64
    }

    fn to_vec(&self) -> ExofsResult<Vec<u8>> {
        let mut out = Vec::new();
        out.try_reserve(self.len)
            .map_err(|_| ExofsError::NoMemory)?;
        let mut copied = 0usize;
        while copied < self.len {
            let page_idx = copied / BLOB_PAGE_SIZE;
            let page_off = copied % BLOB_PAGE_SIZE;
            let n = (self.len - copied).min(BLOB_PAGE_SIZE - page_off);
            if let Some(page) = &self.pages[page_idx] {
                out.extend_from_slice(&page[page_off..page_off + n]);
            } else {
                let new_len = out.len().saturating_add(n);
                out.resize(new_len, 0);
            }
            copied = copied.wrapping_add(n);
        }
        Ok(out)
    }

    fn materialize_snapshot(&mut self) -> ExofsResult<Arc<[u8]>> {
        if let Some(snapshot) = &self.snapshot {
            return Ok(Arc::clone(snapshot));
        }
        let data = self.to_vec()?;
        let snapshot: Arc<[u8]> = Arc::from(data.into_boxed_slice());
        self.snapshot = Some(Arc::clone(&snapshot));
        Ok(snapshot)
    }

    fn read_range(&self, offset: usize, count: usize) -> ExofsResult<Vec<u8>> {
        if count == 0 || offset >= self.len {
            return Ok(Vec::new());
        }
        let read_len = count.min(self.len - offset);
        let mut out = Vec::new();
        out.try_reserve(read_len)
            .map_err(|_| ExofsError::NoMemory)?;

        let mut copied = 0usize;
        while copied < read_len {
            let pos = offset + copied;
            let page_idx = pos / BLOB_PAGE_SIZE;
            let page_off = pos % BLOB_PAGE_SIZE;
            let n = (read_len - copied).min(BLOB_PAGE_SIZE - page_off);
            if let Some(page) = &self.pages[page_idx] {
                out.extend_from_slice(&page[page_off..page_off + n]);
            } else {
                let new_len = out.len().saturating_add(n);
                out.resize(new_len, 0);
            }
            copied = copied.wrapping_add(n);
        }
        Ok(out)
    }

    fn ensure_page(&mut self, page_idx: usize) -> ExofsResult<()> {
        if self.pages.len() <= page_idx {
            let needed = page_idx
                .checked_add(1)
                .and_then(|target| target.checked_sub(self.pages.len()))
                .ok_or(ExofsError::NoSpace)?;
            self.pages
                .try_reserve(needed)
                .map_err(|_| ExofsError::NoMemory)?;
        }
        while self.pages.len() <= page_idx {
            self.pages.push(None);
        }
        Ok(())
    }

    fn write_range(&mut self, offset: usize, bytes: &[u8]) -> ExofsResult<()> {
        if bytes.is_empty() {
            return Ok(());
        }
        let end = offset.checked_add(bytes.len()).ok_or(ExofsError::NoSpace)?;
        let last_page = (end - 1) / BLOB_PAGE_SIZE;
        self.ensure_page(last_page)?;

        let mut copied = 0usize;
        while copied < bytes.len() {
            let pos = offset + copied;
            let page_idx = pos / BLOB_PAGE_SIZE;
            let page_off = pos % BLOB_PAGE_SIZE;
            let n = (bytes.len() - copied).min(BLOB_PAGE_SIZE - page_off);
            let chunk = &bytes[copied..copied + n];
            if Self::is_zero_slice(chunk) && self.pages[page_idx].is_none() {
                copied = copied.wrapping_add(n);
                continue;
            }

            let mut page = Arc::new([0u8; BLOB_PAGE_SIZE]);
            let page_mut = Arc::get_mut(&mut page).ok_or(ExofsError::InternalError)?;
            if let Some(existing) = &self.pages[page_idx] {
                page_mut.copy_from_slice(&existing[..]);
            }
            page_mut[page_off..page_off + n].copy_from_slice(chunk);
            self.pages[page_idx] = if Self::is_zero_slice(page_mut) {
                None
            } else {
                Some(page)
            };
            copied = copied.wrapping_add(n);
        }
        self.len = self.len.max(end);
        self.snapshot = None;
        self.version = next_content_version();
        Ok(())
    }

    fn resize(&mut self, new_len: usize) -> ExofsResult<()> {
        self.version = next_content_version();
        if new_len == 0 {
            self.pages.clear();
            self.snapshot = None;
            self.len = 0;
            return Ok(());
        }

        if new_len > self.len {
            let last_page = (new_len - 1) / BLOB_PAGE_SIZE;
            self.ensure_page(last_page)?;
        } else {
            let keep_pages = new_len.saturating_add(BLOB_PAGE_SIZE - 1) / BLOB_PAGE_SIZE;
            self.pages.truncate(keep_pages);
            let tail = new_len % BLOB_PAGE_SIZE;
            if tail != 0 && !self.pages.is_empty() {
                let page_idx = self.pages.len() - 1;
                if self.pages[page_idx].is_none() {
                    self.len = new_len;
                    self.snapshot = None;
                    return Ok(());
                }
                let mut page = Arc::new([0u8; BLOB_PAGE_SIZE]);
                let page_mut = Arc::get_mut(&mut page).ok_or(ExofsError::InternalError)?;
                if let Some(existing) = &self.pages[page_idx] {
                    page_mut.copy_from_slice(&existing[..]);
                }
                page_mut[tail..].fill(0);
                self.pages[page_idx] = if Self::is_zero_slice(page_mut) {
                    None
                } else {
                    Some(page)
                };
            }
        }

        self.len = new_len;
        self.snapshot = None;
        Ok(())
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// BlobSnapshot
// ─────────────────────────────────────────────────────────────────────────────

/// Frozen content of a blob, taken without copying its data.
///
/// The pages are shared with the cache, which never modifies a page in place
/// (`write_range` and `resize` install a new one): later changes are not seen.
pub struct BlobSnapshot {
    id: BlobId,
    version: u64,
    len: usize,
    pages: Vec<Option<Arc<[u8; BLOB_PAGE_SIZE]>>>,
}

impl BlobSnapshot {
    fn of(id: BlobId, entry: &BlobEntry) -> ExofsResult<Self> {
        let mut pages = Vec::new();
        pages
            .try_reserve_exact(entry.pages.len())
            .map_err(|_| ExofsError::NoMemory)?;
        pages.extend(entry.pages.iter().cloned());
        Ok(Self {
            id,
            version: entry.version,
            len: entry.len,
            pages,
        })
    }

    pub fn id(&self) -> BlobId {
        self.id
    }

    pub fn version(&self) -> u64 {
        self.version
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn to_vec(&self) -> ExofsResult<Vec<u8>> {
        let mut out = Vec::new();
        out.try_reserve_exact(self.len)
            .map_err(|_| ExofsError::NoMemory)?;
        out.resize(self.len, 0);
        self.read_into(0, &mut out);
        Ok(out)
    }

    /// Copies the content starting at `offset` into `out`; bytes past the end of
    /// the blob are set to zero.
    pub fn read_into(&self, offset: usize, out: &mut [u8]) {
        out.fill(0);
        let end = self.len.min(offset.saturating_add(out.len()));
        let mut pos = offset;
        while pos < end {
            let page_off = pos % BLOB_PAGE_SIZE;
            let n = (end - pos).min(BLOB_PAGE_SIZE - page_off);
            if let Some(Some(page)) = self.pages.get(pos / BLOB_PAGE_SIZE) {
                out[pos - offset..pos - offset + n].copy_from_slice(&page[page_off..page_off + n]);
            }
            pos = pos.wrapping_add(n);
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// BlobCacheInner
// ─────────────────────────────────────────────────────────────────────────────

struct BlobCacheInner {
    map: BTreeMap<BlobId, BlobEntry>,
    eviction: EvictionPolicy,
    used: u64,
}

impl BlobCacheInner {
    const fn new() -> Self {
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
    inner: SpinLock<BlobCacheInner>,
    hits: AtomicU64,
    misses: AtomicU64,
    max_bytes: u64,
}

pub static BLOB_CACHE: BlobCache = BlobCache::new_const();

impl BlobCache {
    pub const fn new_const() -> Self {
        Self {
            inner: SpinLock::new(BlobCacheInner::new()),
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
            max_bytes: BLOB_CACHE_MAX_BYTES,
        }
    }

    // ── Read ─────────────────────────────────────────────────────────────────

    /// Returns a shared snapshot of blob data, or `None` if absent.
    pub fn get(&self, id: &BlobId) -> Option<Arc<[u8]>> {
        let mut inner = self.inner.lock();
        let now = crate::arch::time::read_ticks();
        let snapshot = {
            let entry = match inner.map.get_mut(id) {
                Some(entry) => entry,
                None => {
                    self.misses.fetch_add(1, Ordering::Relaxed);
                    CACHE_STATS.record_miss();
                    return None;
                }
            };
            entry.touch(now);
            match entry.materialize_snapshot() {
                Ok(data) => data,
                Err(_) => return None,
            }
        };

        inner.eviction.touch(id);
        self.hits.fetch_add(1, Ordering::Relaxed);
        CACHE_STATS.record_hit();
        Some(snapshot)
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
        Self::insert_locked(&mut inner, self.max_bytes, id, data, dirty)?;
        Ok(true)
    }

    /// Inserts or updates a blob that still has to be saved, in one step: a save
    /// running at the same time never sees the new content marked as clean.
    #[track_caller]
    pub fn insert_dirty(&self, id: BlobId, data: Vec<u8>) -> ExofsResult<()> {
        self.insert_with(id, data, true)
    }

    fn insert_with(&self, id: BlobId, data: Vec<u8>, dirty: bool) -> ExofsResult<()> {
        Self::insert_locked(&mut self.inner.lock(), self.max_bytes, id, data, dirty)
    }

    fn insert_locked(
        inner: &mut BlobCacheInner,
        max: u64,
        id: BlobId,
        data: Vec<u8>,
        dirty: bool,
    ) -> ExofsResult<()> {
        let size = data.len() as u64;
        let now = crate::arch::time::read_ticks();
        // Built first: nothing changes if the memory is missing.
        let mut entry = BlobEntry::new(data, now)?;
        entry.dirty = dirty;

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
        if bytes.is_empty() {
            return Ok(0);
        }

        let end = offset.checked_add(bytes.len()).ok_or(ExofsError::NoSpace)?;
        let now = crate::arch::time::read_ticks();
        let max = self.max_bytes;
        let mut inner = self.inner.lock();

        let old_size = inner
            .map
            .get(&id)
            .map(|e| e.len())
            .ok_or(ExofsError::BlobNotFound)?;
        let new_size = (end as u64).max(old_size);
        let growth = new_size.saturating_sub(old_size);
        if growth > 0 {
            inner.evict_to_fit_except(growth, max, Some(id))?;
        }

        inner.eviction.remove(&id);
        let was_dirty;
        {
            let entry = inner.map.get_mut(&id).ok_or(ExofsError::InternalError)?;
            was_dirty = entry.dirty;
            entry.write_range(offset, bytes)?;
            entry.dirty = true;
            entry.touch(now);
        }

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
        Ok(bytes.len())
    }

    /// Resizes a blob without materializing its content into a contiguous block.
    pub fn resize(&self, id: BlobId, new_len: usize) -> ExofsResult<()> {
        let now = crate::arch::time::read_ticks();
        let max = self.max_bytes;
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

        inner.eviction.remove(&id);
        let was_dirty;
        {
            let entry = inner.map.get_mut(&id).ok_or(ExofsError::BlobNotFound)?;
            was_dirty = entry.dirty;
            entry.resize(new_len)?;
            entry.dirty = true;
            entry.touch(now);
        }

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
    pub fn dirty_ids(&self) -> Vec<BlobId> {
        let inner = self.inner.lock();
        inner
            .map
            .iter()
            .filter(|(k, e)| e.dirty && !k.is_volatile())
            .map(|(k, _)| *k)
            .collect()
    }

    /// True if at least one entry still has to be saved.
    pub fn has_dirty(&self) -> bool {
        let inner = self.inner.lock();
        inner.map.iter().any(|(k, e)| e.dirty && !k.is_volatile())
    }

    /// Freezes one blob, `None` if it is not in the cache.
    pub fn snapshot(&self, id: &BlobId) -> ExofsResult<Option<BlobSnapshot>> {
        let inner = self.inner.lock();
        inner.map.get(id).map(|e| BlobSnapshot::of(*id, e)).transpose()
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

    // ── Statistics ────────────────────────────────────────────────────────────

    pub fn used_bytes(&self) -> u64 {
        self.inner.lock().used
    }

    pub fn n_entries(&self) -> usize {
        self.inner.lock().map.len()
    }

    /// Returns the list of all `BlobId`s present in the cache.
    pub fn list_keys(&self) -> ExofsResult<Vec<BlobId>> {
        let inner = self.inner.lock();
        let mut keys = Vec::new();
        keys.try_reserve(inner.map.len())
            .map_err(|_| ExofsError::NoMemory)?;
        for k in inner.map.keys() {
            keys.push(*k);
        }
        Ok(keys)
    }

    pub fn hits(&self) -> u64 {
        self.hits.load(Ordering::Relaxed)
    }
    pub fn misses(&self) -> u64 {
        self.misses.load(Ordering::Relaxed)
    }
    pub fn max_bytes(&self) -> u64 {
        self.max_bytes
    }

    pub fn hit_ratio_pct(&self) -> u64 {
        let h = self.hits();
        let m = self.misses();
        let t = h.wrapping_add(m);
        if t == 0 {
            0
        } else {
            h * 100 / t
        }
    }

    /// Evicts `n` candidate entries (coldest).
    pub fn evict_n(&self, n: usize) -> u64 {
        let mut inner = self.inner.lock();
        let victims = inner.eviction.pick_eviction_candidates(n);
        let mut freed = 0u64;
        for id in &victims {
            if id.is_volatile() || inner.map.get(id).map(|e| e.dirty).unwrap_or(false) {
                continue;
            }
            if let Some(e) = inner.map.remove(id) {
                let sz = e.len();
                inner.eviction.remove(id);
                inner.used = inner.used.saturating_sub(sz);
                freed = freed.saturating_add(sz);
                CACHE_STATS.record_eviction(sz);
            }
        }
        freed
    }

    /// Evicts clean entries only.
    ///
    /// # Error
    /// Returns `Err(ExofsError::DirtyDataLoss(n))` if `n` dirty entries
    /// would be lost. Call `flush_dirty_to_disk()` before, or use
    /// `flush_all_force()` only in panic/emergency shutdown contexts.
    pub fn evict_clean_only(&self) -> ExofsResult<()> {
        let mut inner = self.inner.lock();
        // The content of a pipe or a socket exists nowhere else.
        let dirty_count = inner.map.iter().filter(|(k, e)| e.dirty || k.is_volatile()).count();
        if dirty_count > 0 {
            return Err(ExofsError::DirtyDataLoss(dirty_count));
        }
        inner.map.clear();
        inner.used = 0;
        Ok(())
    }

    /// Historical compatibility: does not perform writeback.
    ///
    /// The precise name is `evict_clean_only()`. New callers should
    /// use it to avoid confusing eviction and disk persistence.
    pub fn flush_all(&self) -> ExofsResult<()> {
        self.evict_clean_only()
    }

    /// Clears the cache without checking — ONLY for panic/emergency shutdown.
    ///
    /// # Semantic Safety
    /// Dirty entries are lost without writing to disk.
    /// Do not call outside of an unrecoverable shutdown context.
    pub fn flush_all_force(&self) {
        let mut inner = self.inner.lock();
        let lost: u64 = inner
            .map
            .values()
            .filter(|e| e.dirty)
            .map(|e| e.len())
            .sum();
        if lost > 0 {
            CACHE_STATS.record_eviction(lost);
        }
        inner.map.clear();
        inner.used = 0;
    }

    /// Returns data of all dirty entries for disk write.
    ///
    /// The caller is responsible for calling `mark_clean()` after successful write.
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

// ─────────────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
use crate::fs::exofs::test_support::TestUnwrapExt;
#[cfg(test)]
mod tests {
    use super::*;

    fn blob(b: u8) -> BlobId {
        BlobId([b; 32])
    }

    #[test]
    fn test_insert_and_get() {
        let c = BlobCache::new_const();
        c.insert(blob(1), alloc::vec![0u8; 64]).test_unwrap();
        assert!(c.get(&blob(1)).is_some());
    }

    #[test]
    fn test_page_payload_keeps_arc_allocation_within_4k() {
        assert_eq!(BLOB_PAGE_SIZE + ARC_HEADER_BYTES, BLOB_ALLOC_PAGE_BYTES);
    }

    #[test]
    fn test_miss_increments_counter() {
        let c = BlobCache::new_const();
        assert!(c.get(&blob(42)).is_none());
        assert_eq!(c.misses(), 1);
    }

    #[test]
    fn test_hit_increments_counter() {
        let c = BlobCache::new_const();
        c.insert(blob(1), alloc::vec![0u8; 32]).test_unwrap();
        c.get(&blob(1));
        assert_eq!(c.hits(), 1);
    }

    #[test]
    fn test_get_reuses_arc_snapshot() {
        let c = BlobCache::new_const();
        c.insert(blob(11), b"snapshot".to_vec()).test_unwrap();
        let first = c.get(&blob(11)).test_unwrap();
        let second = c.get(&blob(11)).test_unwrap();
        assert!(Arc::ptr_eq(&first, &second));
    }

    #[test]
    fn test_write_at_invalidates_arc_snapshot() {
        let c = BlobCache::new_const();
        c.insert(blob(12), b"abcdef".to_vec()).test_unwrap();
        let before = c.get(&blob(12)).test_unwrap();
        c.write_at(blob(12), 2, b"XY").test_unwrap();
        let after = c.get(&blob(12)).test_unwrap();
        assert!(!Arc::ptr_eq(&before, &after));
        assert_eq!(&after[..], b"abXYef");
    }

    #[test]
    fn test_invalidate_removes_entry() {
        let c = BlobCache::new_const();
        c.insert(blob(1), alloc::vec![0u8; 32]).test_unwrap();
        c.invalidate(&blob(1));
        assert!(c.get(&blob(1)).is_none());
    }

    #[test]
    fn test_mark_dirty_and_clean() {
        let c = BlobCache::new_const();
        c.insert(blob(1), alloc::vec![0u8; 32]).test_unwrap();
        c.mark_dirty(&blob(1)).test_unwrap();
        assert_eq!(c.dirty_ids().len(), 1);
        assert!(c.is_dirty(&blob(1)));
        c.mark_clean(&blob(1)).test_unwrap();
        assert_eq!(c.dirty_ids().len(), 0);
        assert!(!c.is_dirty(&blob(1)));
    }

    #[test]
    fn test_evict_n_skips_dirty_entries() {
        let c = BlobCache::new_const();
        c.insert(blob(21), alloc::vec![0u8; 64]).test_unwrap();
        c.mark_dirty(&blob(21)).test_unwrap();
        assert_eq!(c.evict_n(1), 0);
        assert!(c.contains(&blob(21)));
    }

    #[test]
    fn test_mark_dirty_absent_returns_err() {
        let c = BlobCache::new_const();
        assert!(c.mark_dirty(&blob(99)).is_err());
    }

    #[test]
    fn test_used_bytes_tracks_insertions() {
        let c = BlobCache::new_const();
        c.insert(blob(1), alloc::vec![0u8; 128]).test_unwrap();
        assert_eq!(c.used_bytes(), 128);
    }

    #[test]
    fn test_used_bytes_decreases_on_invalidate() {
        let c = BlobCache::new_const();
        c.insert(blob(1), alloc::vec![0u8; 128]).test_unwrap();
        c.invalidate(&blob(1));
        assert_eq!(c.used_bytes(), 0);
    }

    #[test]
    fn test_contains() {
        let c = BlobCache::new_const();
        assert!(!c.contains(&blob(5)));
        c.insert(blob(5), alloc::vec![0u8; 8]).test_unwrap();
        assert!(c.contains(&blob(5)));
    }

    #[test]
    fn test_len_does_not_clone_blob() {
        let c = BlobCache::new_const();
        c.insert(blob(6), alloc::vec![0u8; 128]).test_unwrap();
        assert_eq!(c.len(&blob(6)), Some(128));
        assert_eq!(c.hits(), 0);
    }

    #[test]
    fn test_read_at_returns_only_requested_range() {
        let c = BlobCache::new_const();
        c.insert(blob(7), b"abcdef".to_vec()).test_unwrap();
        let out = c.read_at(&blob(7), 2, 3).test_unwrap();
        assert_eq!(&out[..], b"cde");
    }

    #[test]
    fn test_write_at_updates_existing_blob_in_place() {
        let c = BlobCache::new_const();
        c.insert(blob(8), b"abcdef".to_vec()).test_unwrap();
        c.write_at(blob(8), 2, b"XY").test_unwrap();
        let out = c.get(&blob(8)).test_unwrap();
        assert_eq!(&out[..], b"abXYef");
        assert_eq!(c.used_bytes(), 6);
    }

    #[test]
    fn test_write_at_extends_sparse_blob() {
        let c = BlobCache::new_const();
        c.insert(blob(9), Vec::new()).test_unwrap();
        c.write_at(blob(9), 4, b"xy").test_unwrap();
        let out = c.get(&blob(9)).test_unwrap();
        assert_eq!(&out[..], b"\0\0\0\0xy");
        assert_eq!(c.used_bytes(), 6);
    }

    #[test]
    fn test_write_at_never_creates_a_partial_blob() {
        let c = BlobCache::new_const();
        assert_eq!(c.write_at(blob(9), 4, b"xy"), Err(ExofsError::BlobNotFound));
        assert!(!c.contains(&blob(9)));
    }

    #[test]
    fn test_insert_if_absent_keeps_newer_content() {
        let c = BlobCache::new_const();
        // Out of date when it arrives: refused.
        assert_eq!(c.insert_if_absent(blob(1), b"old".to_vec(), false, || false), Ok(false));
        assert!(!c.contains(&blob(1)));
        assert_eq!(c.insert_if_absent(blob(1), b"disk".to_vec(), false, || true), Ok(true));
        assert!(!c.is_dirty(&blob(1)));
        c.write_at(blob(1), 0, b"D").test_unwrap();
        // Already there: the changed content and its mark stay.
        assert_eq!(c.insert_if_absent(blob(1), b"disk".to_vec(), false, || true), Ok(true));
        assert_eq!(&c.get(&blob(1)).test_unwrap()[..], b"Disk");
        assert!(c.is_dirty(&blob(1)));
    }

    #[test]
    fn test_mark_clean_if_only_for_the_saved_version() {
        let c = BlobCache::new_const();
        c.insert_dirty(blob(1), b"one".to_vec()).test_unwrap();
        let saved = c.snapshot(&blob(1)).test_unwrap().test_unwrap();
        c.write_at(blob(1), 0, b"O").test_unwrap();
        assert!(!c.mark_clean_if(&blob(1), saved.version()));
        assert!(c.is_dirty(&blob(1)));
        // The frozen content did not follow the change.
        assert_eq!(saved.to_vec().test_unwrap(), b"one");
        let saved = c.snapshot(&blob(1)).test_unwrap().test_unwrap();
        assert!(c.mark_clean_if(&blob(1), saved.version()));
        assert!(!c.is_dirty(&blob(1)) && !c.has_dirty());
    }

    #[test]
    fn test_snapshot_dirty_takes_what_must_be_saved_only() {
        let c = BlobCache::new_const();
        let mut pipe = [0u8; 32];
        pipe[..4].copy_from_slice(&[0xF1, b'E', b'X', b'O']);
        assert!(BlobId(pipe).is_volatile());
        c.insert(blob(1), b"clean".to_vec()).test_unwrap();
        c.insert_dirty(blob(2), alloc::vec![7u8; 9000]).test_unwrap();
        c.insert_dirty(BlobId(pipe), b"in a pipe".to_vec()).test_unwrap();
        let (blobs, seen) = c.snapshot_dirty(|ids| Ok(ids.to_vec())).test_unwrap();
        assert_eq!(seen, [blob(2)]);
        assert_eq!(blobs.len(), 1);
        c.resize(blob(2), 1).test_unwrap();
        // Any part can be read, and what is past the end is zero.
        let mut part = [1u8; 6000];
        blobs[0].read_into(4096, &mut part);
        assert!(part[..9000 - 4096].iter().all(|&b| b == 7));
        assert!(part[9000 - 4096..].iter().all(|&b| b == 0));
        // An open pipe is never thrown away to make room.
        c.evict_n(3);
        assert!(c.contains(&BlobId(pipe)) && c.contains(&blob(2)) && !c.contains(&blob(1)));
    }

    #[test]
    fn test_room_is_made_behind_entries_that_must_stay() {
        // The oldest entries are pipes and unsaved files: the cache must look further.
        let mut c = BlobCache::new_const();
        c.max_bytes = 1000;
        for i in 0..6u8 {
            let mut pipe = [0u8; 32];
            pipe[..5].copy_from_slice(&[0xF1, b'E', b'X', b'O', i]);
            c.insert(BlobId(pipe), alloc::vec![1u8; 10]).test_unwrap();
            c.insert_dirty(blob(i + 1), alloc::vec![2u8; 10]).test_unwrap();
        }
        for i in 0..88u8 {
            c.insert(blob(100 + i), alloc::vec![3u8; 10]).test_unwrap();
        }
        assert_eq!(c.used_bytes(), 1000);
        // Needs every one of the 88 saved entries.
        c.insert(blob(50), alloc::vec![4u8; 880]).test_unwrap();
        assert_eq!(c.n_entries(), 13);
        // Now nothing can leave except the last one.
        c.mark_dirty(&blob(50)).test_unwrap();
        assert_eq!(c.insert(blob(51), alloc::vec![5u8; 1]), Err(ExofsError::NoSpace));
        assert_eq!(c.used_bytes(), 1000);
    }

    #[test]
    fn test_zero_writes_remain_sparse() {
        let c = BlobCache::new_const();
        let id = blob(13);
        let zeros = alloc::vec![0u8; 1024 * 1024];
        c.insert(id, Vec::new()).test_unwrap();

        let mut idx = 0usize;
        while idx < 8 {
            c.write_at(id, idx * 1024 * 1024, &zeros).test_unwrap();
            idx = idx.wrapping_add(1);
        }

        assert_eq!(c.len(&id), Some(8 * 1024 * 1024));
        let inner = c.inner.lock();
        let entry = inner.map.get(&id).unwrap();
        assert!(entry.pages.iter().all(|page| page.is_none()));
    }

    #[test]
    fn test_resize_grow_remains_sparse() {
        let c = BlobCache::new_const();
        let id = blob(14);
        c.insert(id, Vec::new()).test_unwrap();
        c.resize(id, 128 * 1024 * 1024).test_unwrap();

        assert_eq!(c.len(&id), Some(128 * 1024 * 1024));
        let inner = c.inner.lock();
        let entry = inner.map.get(&id).unwrap();
        assert!(entry.pages.iter().all(|page| page.is_none()));
    }

    #[test]
    fn test_write_at_handles_16_mib_without_contiguous_blob() {
        let c = BlobCache::new_const();
        let id = blob(10);
        let block = alloc::vec![0x5Au8; 1024 * 1024];
        c.insert(id, Vec::new()).test_unwrap();

        let mut idx = 0usize;
        while idx < 16 {
            c.write_at(id, idx * 1024 * 1024, &block).test_unwrap();
            idx += 1;
        }

        assert_eq!(c.len(&id), Some(16 * 1024 * 1024));
        let tail = c.read_at(&id, 15 * 1024 * 1024, 1024).test_unwrap();
        assert_eq!(tail.len(), 1024);
        assert!(tail.iter().all(|byte| *byte == 0x5A));
    }

    #[test]
    fn test_flush_all_clean_succeeds() {
        let c = BlobCache::new_const();
        c.insert(blob(1), alloc::vec![0u8; 64]).test_unwrap();
        c.flush_all().test_unwrap();
        assert_eq!(c.n_entries(), 0);
    }

    #[test]
    fn test_flush_all_dirty_returns_err() {
        let c = BlobCache::new_const();
        c.insert(blob(1), alloc::vec![0u8; 64]).test_unwrap();
        c.mark_dirty(&blob(1)).test_unwrap();
        assert!(c.flush_all().is_err());
        assert_eq!(c.n_entries(), 1);
    }

    #[test]
    fn test_flush_all_force_clears_dirty() {
        let c = BlobCache::new_const();
        c.insert(blob(1), alloc::vec![0u8; 64]).test_unwrap();
        c.mark_dirty(&blob(1)).test_unwrap();
        c.flush_all_force();
        assert_eq!(c.n_entries(), 0);
    }

    #[test]
    fn test_hit_ratio_pct() {
        let c = BlobCache::new_const();
        c.insert(blob(1), alloc::vec![0u8; 16]).test_unwrap();
        c.get(&blob(1));
        c.get(&blob(1));
        c.get(&blob(2));
        assert_eq!(c.hit_ratio_pct(), 66);
    }
}
