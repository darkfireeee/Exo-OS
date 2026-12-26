//! blob_cache.rs — ExoFS raw blob cache (no_std).
//!
//! `BlobCache`: LRU/ARC cache of blob data indexed by `BlobId`.
//! `BLOB_CACHE`: static global instance.
//! Rules: OOM-02, ARITH-02, RECUR-01.

extern crate alloc;
use alloc::collections::BTreeMap;
use alloc::sync::Arc;
use alloc::vec::Vec;

use core::sync::atomic::{AtomicU64, Ordering};

use super::cache_eviction::{EvictionAlgorithm, EvictionPolicy};
use super::cache_stats::CACHE_STATS;
use crate::fs::exofs::core::blob_id::BlobIdHasher;
use crate::fs::exofs::core::{BlobId, ExofsError, ExofsResult};
use crate::memory::core::constants::{BUDDY_MAX_BYTES, PAGE_SIZE};
use crate::scheduler::sync::spinlock::SpinLock;

// ─────────────────────────────────────────────────────────────────────────────
// Constants
// ─────────────────────────────────────────────────────────────────────────────

const BLOB_CACHE_MAX_BYTES: u64 = 256 * 1024 * 1024;
const BLOB_ALLOC_PAGE_BYTES: usize = 4096;
const ARC_HEADER_BYTES: usize = core::mem::size_of::<usize>() * 2;
const BLOB_PAGE_SIZE: usize = BLOB_ALLOC_PAGE_BYTES - ARC_HEADER_BYTES;

type Page = Arc<[u8; BLOB_PAGE_SIZE]>;

/// Largest buffer the kernel can allocate in one piece: a buddy block, less its header page.
const MAX_CONTIGUOUS_BYTES: usize = BUDDY_MAX_BYTES - PAGE_SIZE;

/// Empty buffer with room for `len` items in one piece.
///
/// The limit is checked here because unit tests run on an allocator that has none: a file
/// too large for the kernel would only fail on a real boot.
pub(crate) fn contiguous_buffer<T>(len: usize) -> ExofsResult<Vec<T>> {
    let mut out = Vec::new();
    if len.saturating_mul(core::mem::size_of::<T>()) > MAX_CONTIGUOUS_BYTES
        || out.try_reserve_exact(len).is_err()
    {
        return Err(ExofsError::NoMemory);
    }
    Ok(out)
}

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

    /// Fails without stopping the kernel when memory runs out.
    fn zero_page() -> ExofsResult<Arc<[u8; BLOB_PAGE_SIZE]>> {
        Arc::try_new([0u8; BLOB_PAGE_SIZE]).map_err(|_| ExofsError::NoMemory)
    }

    fn page_from_slice(data: &[u8]) -> ExofsResult<Option<Arc<[u8; BLOB_PAGE_SIZE]>>> {
        if Self::is_zero_slice(data) {
            return Ok(None);
        }
        let mut page = Self::zero_page()?;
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
        let mut out = contiguous_buffer(self.len)?;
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
        let mut out = contiguous_buffer(read_len)?;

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

    /// The pages of which a write in `[offset, end)` keeps a part: the first one and the last one.
    fn kept_pages(&self, offset: usize, end: usize) -> [Option<Page>; 2] {
        let kept = |at: usize| self.pages.get(at / BLOB_PAGE_SIZE).filter(|_| at % BLOB_PAGE_SIZE != 0).cloned().flatten();
        [kept(offset), kept(end)]
    }

    /// Installs all together the pages of [`changed_pages`]: until then, nothing has changed.
    fn install(&mut self, offset: usize, end: usize, changed: Vec<Option<Page>>) -> ExofsResult<()> {
        let first = offset / BLOB_PAGE_SIZE;
        self.ensure_page(first + changed.len() - 1)?;
        for (place, page) in self.pages[first..].iter_mut().zip(changed) {
            *place = page;
        }
        self.len = self.len.max(end);
        self.snapshot = None;
        self.version = next_content_version();
        Ok(())
    }

    #[cfg(test)]
    fn write_range(&mut self, offset: usize, bytes: &[u8]) -> ExofsResult<()> {
        let end = offset + bytes.len();
        let changed = changed_pages(self.kept_pages(offset, end), offset, bytes)?;
        self.install(offset, end, changed)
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
            // The end of the last page must be zero if the blob grows again.
            let last_page = (new_len - 1) / BLOB_PAGE_SIZE;
            let tail = new_len - last_page * BLOB_PAGE_SIZE;
            let cut = match self.pages.get(last_page) {
                Some(Some(page)) => Self::page_from_slice(&page[..tail])?,
                _ => None,
            };
            self.pages.truncate(last_page + 1);
            if let Some(last) = self.pages.get_mut(last_page) {
                *last = cut;
            }
        }

        self.len = new_len;
        self.snapshot = None;
        Ok(())
    }
}

/// The pages of a blob once `bytes`, that are not empty, are written at `offset`. `kept`: see
/// [`BlobEntry::kept_pages`]. None of this needs the cache.
fn changed_pages(kept: [Option<Page>; 2], offset: usize, bytes: &[u8]) -> ExofsResult<Vec<Option<Page>>> {
    let end = offset + bytes.len();
    let (first, last) = (offset / BLOB_PAGE_SIZE, (end - 1) / BLOB_PAGE_SIZE);
    let mut changed = contiguous_buffer(last - first + 1)?;
    let mut copied = 0;
    while copied < bytes.len() {
        let from = (offset + copied) % BLOB_PAGE_SIZE;
        let size = (bytes.len() - copied).min(BLOB_PAGE_SIZE - from);
        let piece = &bytes[copied..copied + size];
        // The same page if the write is inside a single one.
        let former = if from != 0 { &kept[0] } else if from + size != BLOB_PAGE_SIZE { &kept[1] } else { &None };
        let mut page = None;
        if former.is_some() || !BlobEntry::is_zero_slice(piece) {
            let mut new = BlobEntry::zero_page()?;
            let content = Arc::get_mut(&mut new).ok_or(ExofsError::InternalError)?;
            if let Some(former) = former {
                content.copy_from_slice(&former[..]);
            }
            content[from..from + size].copy_from_slice(piece);
            page = (!BlobEntry::is_zero_slice(content)).then_some(new);
        }
        changed.push(page);
        copied += size;
    }
    Ok(changed)
}

// ─────────────────────────────────────────────────────────────────────────────
// BlobPageWriter
// ─────────────────────────────────────────────────────────────────────────────

/// Content of a blob received piece by piece, in order, and kept in cache pages: a file
/// larger than the biggest allocation of the kernel can only be read from the disk this way.
pub struct BlobPageWriter {
    pages: Vec<Option<Arc<[u8; BLOB_PAGE_SIZE]>>>,
    /// Start of the next page.
    partial: Vec<u8>,
}

impl BlobPageWriter {
    /// For a blob of `len` bytes.
    pub fn new(len: usize) -> ExofsResult<Self> {
        Ok(Self {
            pages: contiguous_buffer(len.div_ceil(BLOB_PAGE_SIZE))?,
            partial: contiguous_buffer(BLOB_PAGE_SIZE)?,
        })
    }

    pub fn push(&mut self, mut data: &[u8]) -> ExofsResult<()> {
        while !data.is_empty() {
            let (now, later) = data.split_at(data.len().min(BLOB_PAGE_SIZE - self.partial.len()));
            self.partial.extend_from_slice(now);
            data = later;
            if self.partial.len() == BLOB_PAGE_SIZE {
                self.end_page()?;
            }
        }
        Ok(())
    }

    fn end_page(&mut self) -> ExofsResult<()> {
        self.pages.try_reserve(1).map_err(|_| ExofsError::NoMemory)?;
        self.pages.push(BlobEntry::page_from_slice(&self.partial)?);
        self.partial.clear();
        Ok(())
    }

    fn into_entry(mut self, now: u64) -> ExofsResult<BlobEntry> {
        let len = self.pages.len() * BLOB_PAGE_SIZE + self.partial.len();
        if !self.partial.is_empty() {
            self.end_page()?;
        }
        let mut entry = BlobEntry::new(Vec::new(), now)?;
        entry.pages = self.pages;
        entry.len = len;
        Ok(entry)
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

    /// BLAKE3 of the content (rule HASH-01: raw data).
    pub fn content_hash(&self) -> BlobId {
        let mut hasher = BlobIdHasher::new();
        for i in 0..self.pages.len() {
            let start = i * BLOB_PAGE_SIZE;
            let n = self.len.saturating_sub(start).min(BLOB_PAGE_SIZE);
            hasher.update(match &self.pages[i] {
                Some(page) => &page[..n],
                None => &[0u8; BLOB_PAGE_SIZE][..n],
            });
        }
        hasher.finalize()
    }

    pub fn to_vec(&self) -> ExofsResult<Vec<u8>> {
        let mut out = contiguous_buffer(self.len)?;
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

/// The bytes of a blob that follow a place, without copying them. As in a [`BlobSnapshot`], what changes later is not
/// seen, and the cache may be used by others meanwhile.
pub struct BlobPieces {
    pages: [Option<Page>; Self::MOST],
    /// Of the first page.
    start: usize,
    len: usize,
}

impl BlobPieces {
    const MOST: usize = 17;
    /// It has all the bytes asked for, up to this many.
    pub const SIZE: usize = (Self::MOST - 1) * BLOB_PAGE_SIZE;

    fn of(entry: &BlobEntry, offset: usize, count: usize) -> Self {
        let len = entry.len.saturating_sub(offset).min(count).min(Self::SIZE);
        let (first, start) = (offset / BLOB_PAGE_SIZE, offset % BLOB_PAGE_SIZE);
        let used = (start + len).div_ceil(BLOB_PAGE_SIZE);
        let page = |i: usize| entry.pages.get(first + i).filter(|_| i < used).cloned().flatten();
        Self { pages: core::array::from_fn(page), start, len }
    }

    pub fn len(&self) -> usize {
        self.len
    }

    /// Calls `take` with each piece and its place, until it says no. True if it has taken all of them.
    pub fn each(&self, mut take: impl FnMut(usize, &[u8]) -> bool) -> bool {
        static HOLE: [u8; BLOB_PAGE_SIZE] = [0; BLOB_PAGE_SIZE];
        let mut done = 0;
        while done < self.len {
            let at = self.start + done;
            let (page, from) = (&self.pages[at / BLOB_PAGE_SIZE], at % BLOB_PAGE_SIZE);
            let size = (self.len - done).min(BLOB_PAGE_SIZE - from);
            if !take(done, &page.as_deref().unwrap_or(&HOLE)[from..from + size]) {
                return false;
            }
            done += size;
        }
        true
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
    max_bytes: AtomicU64,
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

    #[cfg(test)]
    pub fn hits(&self) -> u64 {
        self.hits.load(Ordering::Relaxed)
    }
    #[cfg(test)]
    pub fn misses(&self) -> u64 {
        self.misses.load(Ordering::Relaxed)
    }
    pub fn max_bytes(&self) -> u64 {
        self.max_bytes.load(Ordering::Relaxed)
    }

    /// Leaves most of the memory of a small machine to the programs: nothing takes pages back
    /// from the cache when memory runs out.
    pub fn limit_to_memory(&self, total_bytes: u64) {
        self.max_bytes.fetch_min(total_bytes / 4, Ordering::Relaxed);
    }

    #[cfg(test)]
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
    #[cfg(test)]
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
    #[cfg(test)]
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
    #[cfg(test)]
    pub fn flush_all(&self) -> ExofsResult<()> {
        self.evict_clean_only()
    }

    /// Clears the cache without checking — ONLY for panic/emergency shutdown.
    ///
    /// # Semantic Safety
    /// Dirty entries are lost without writing to disk.
    /// Do not call outside of an unrecoverable shutdown context.
    #[cfg(test)]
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

    /// The pages made while reading the disk are those of the same content in one piece.
    #[test]
    fn test_page_writer_same_as_one_buffer() {
        let sizes = [0, 1, 4096, BLOB_PAGE_SIZE - 1, BLOB_PAGE_SIZE, BLOB_PAGE_SIZE + 1];
        let sizes = sizes.into_iter().chain([3 * BLOB_PAGE_SIZE, 5 * BLOB_PAGE_SIZE + 77]);
        for len in sizes {
            // The third page is a hole.
            let hole = 2 * BLOB_PAGE_SIZE..3 * BLOB_PAGE_SIZE;
            let data: Vec<u8> =
                (0..len).map(|i| if hole.contains(&i) { 0 } else { (i % 251) as u8 + 1 }).collect();
            for chunk in [1, 511, 4096, BLOB_PAGE_SIZE, 3 * BLOB_PAGE_SIZE + 5] {
                let mut writer = BlobPageWriter::new(len).test_unwrap();
                data.chunks(chunk).for_each(|c| writer.push(c).test_unwrap());
                let entry = writer.into_entry(0).test_unwrap();
                assert_eq!(entry.len, len);
                assert_eq!(entry.pages, BlobEntry::new(data.clone(), 0).test_unwrap().pages);
                assert!(!entry.dirty);
                let frozen = BlobSnapshot::of(blob(1), &entry).test_unwrap();
                assert_eq!(frozen.content_hash(), BlobId::from_bytes_blake3(&data));
                assert_eq!(frozen.to_vec().test_unwrap(), data);
            }
        }
    }

    #[test]
    fn test_contiguous_buffer_has_the_limit_of_the_kernel() {
        assert!(contiguous_buffer::<u8>(MAX_CONTIGUOUS_BYTES).is_ok());
        assert!(contiguous_buffer::<u8>(MAX_CONTIGUOUS_BYTES + 1).is_err());
        assert!(contiguous_buffer::<u64>(MAX_CONTIGUOUS_BYTES / 8 + 1).is_err());
    }

    /// Writes of every size and place, against a simple model.
    #[test]
    fn a_write_changes_its_bytes_and_no_other() {
        let mut entry = BlobEntry::new(Vec::new(), 0).test_unwrap();
        let (mut model, mut random): (Vec<u8>, u64) = (Vec::new(), 0x9E37_79B9_7F4A_7C15);
        for turn in 0..4000 {
            random = random.wrapping_mul(0xD1B5_4A32_D192_ED03).rotate_left(23);
            let edge = (random >> 40) as usize % 5 * BLOB_PAGE_SIZE;
            let offset = (edge + (random >> 20) as usize % 9).saturating_sub(4);
            let size = 1 + (random >> 8) as usize % [6, BLOB_PAGE_SIZE + 5, 3 * BLOB_PAGE_SIZE][turn % 3];
            // Zeros now and then: they leave holes.
            let bytes: Vec<u8> = (0..size).map(|i| if random & 3 == 0 { 0 } else { (i + turn) as u8 }).collect();
            entry.write_range(offset, &bytes).test_unwrap();
            model.resize(model.len().max(offset + size), 0);
            model[offset..offset + size].copy_from_slice(&bytes);
            assert_eq!(entry.len, model.len());
            // A hole is never kept as a page of zeros.
            assert!(entry.pages.iter().flatten().all(|page| !BlobEntry::is_zero_slice(&page[..])));
            let from = (random >> 30) as usize % (model.len() + 10);
            let (pieces, want) = (BlobPieces::of(&entry, from, size), model.get(from..).unwrap_or(&[]));
            let mut got = Vec::new();
            assert!(pieces.each(|at, piece| {
                assert_eq!(at, got.len());
                got.extend_from_slice(piece);
                true
            }));
            assert_eq!(got, want[..want.len().min(size).min(BlobPieces::SIZE)]);
            if turn % 50 == 49 {
                assert_eq!(entry.to_vec().test_unwrap(), model);
                (entry, model) = (BlobEntry::new(Vec::new(), 0).test_unwrap(), Vec::new());
            }
        }
    }

    /// Writers of the same blob at the same time: each one adds to its own bytes, and none is lost.
    #[test]
    fn writers_together_lose_nothing() {
        const WRITERS: usize = 4;
        const TURNS: usize = 300;
        let cache = BlobCache::new_const();
        cache.insert(blob(1), Vec::new()).test_unwrap();
        std::thread::scope(|scope| {
            for who in 0..WRITERS {
                let cache = &cache;
                scope.spawn(move || {
                    for turn in 0..TURNS {
                        // All in the same page.
                        cache.write_at(blob(1), (turn * WRITERS + who) * 2, &[who as u8 + 1; 2]).test_unwrap();
                        // At the end, wherever it is.
                        while cache.write_at_if(blob(1), 9000 + turn, &[7], |_| turn % 2 == 0).test_unwrap().is_some() != (turn % 2 == 0) {}
                    }
                });
            }
        });
        let bytes = cache.read_at(&blob(1), 0, TURNS * WRITERS * 2).test_unwrap();
        assert!(bytes.chunks(2).enumerate().all(|(i, pair)| pair == [(i % WRITERS) as u8 + 1; 2]));
    }

    /// Two programs add lines to the same file: each line finds its own place.
    #[test]
    fn what_is_added_at_the_end_is_never_covered() {
        let cache = BlobCache::new_const();
        cache.insert(blob(1), Vec::new()).test_unwrap();
        std::thread::scope(|scope| {
            for who in 1..=3u8 {
                let cache = &cache;
                scope.spawn(move || {
                    for _ in 0..400 {
                        let add = || {
                            let end = cache.len(&blob(1)).test_unwrap();
                            cache.write_at_if(blob(1), end, &[who; 7], |len| len == end).test_unwrap()
                        };
                        while add().is_none() {}
                    }
                });
            }
        });
        let bytes = cache.read_at(&blob(1), 0, usize::MAX).test_unwrap();
        assert_eq!(bytes.len(), 3 * 400 * 7);
        assert!(bytes.chunks(7).all(|line| line == [line[0]; 7]));
    }

    /// A blob cut in the middle of a page, then extended: zeros after the cut.
    #[test]
    fn test_resize_leaves_no_old_bytes() {
        for keep in [1, BLOB_PAGE_SIZE - 1, BLOB_PAGE_SIZE, BLOB_PAGE_SIZE + 9] {
            let full = 2 * BLOB_PAGE_SIZE + 100;
            let mut entry = BlobEntry::new(alloc::vec![7u8; full], 0).test_unwrap();
            entry.resize(keep).test_unwrap();
            assert_eq!(entry.pages.len(), keep.div_ceil(BLOB_PAGE_SIZE));
            entry.resize(full).test_unwrap();
            let mut want = alloc::vec![7u8; keep];
            want.resize(full, 0);
            assert_eq!(entry.to_vec().test_unwrap(), want);
        }
    }

    #[test]
    fn test_cache_is_smaller_on_a_small_machine() {
        let c = BlobCache::new_const();
        c.limit_to_memory(1 << 40);
        assert_eq!(c.max_bytes(), BLOB_CACHE_MAX_BYTES);
        c.limit_to_memory(4 * 10_000);
        assert_eq!(c.max_bytes(), 10_000);
        c.insert(blob(1), alloc::vec![1u8; 8_000]).test_unwrap();
        // A write that does not fit is refused, and the blob is as before.
        assert_eq!(c.write_at(blob(1), 8_000, &[2u8; 4_000]), Err(ExofsError::NoSpace));
        assert_eq!(c.len(&blob(1)), Some(8_000));
        assert_eq!(c.insert(blob(2), alloc::vec![1u8; 10_001]), Err(ExofsError::NoSpace));
    }

    /// Too large for one buffer is an error, not a missing blob: `content` would start again
    /// for ever.
    #[test]
    fn test_blob_too_large_for_one_buffer_is_not_absent() {
        let c = BlobCache::new_const();
        c.insert(blob(1), Vec::new()).test_unwrap();
        c.resize(blob(1), MAX_CONTIGUOUS_BYTES + 1).test_unwrap();
        assert_eq!(c.get_checked(&blob(1)), Err(ExofsError::NoMemory));
        assert_eq!(c.get_checked(&blob(2)), Ok(None));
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
        c.max_bytes = AtomicU64::new(1000);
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
