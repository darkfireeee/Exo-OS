//! One content in memory, page by page.

use alloc::sync::Arc;
use alloc::vec::Vec;

use core::sync::atomic::{AtomicU64, Ordering};

use crate::fs::exofs::core::{ExofsError, ExofsResult};
use crate::memory::core::constants::{BUDDY_MAX_BYTES, PAGE_SIZE};

// ─────────────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
use crate::fs::exofs::test_support::TestUnwrapExt;

// ─────────────────────────────────────────────────────────────────────────────
// Constants
// ─────────────────────────────────────────────────────────────────────────────

pub(super) const BLOB_CACHE_MAX_BYTES: u64 = 256 * 1024 * 1024;
pub(super) const BLOB_ALLOC_PAGE_BYTES: usize = 4096;
pub(super) const ARC_HEADER_BYTES: usize = core::mem::size_of::<usize>() * 2;
pub(super) const BLOB_PAGE_SIZE: usize = BLOB_ALLOC_PAGE_BYTES - ARC_HEADER_BYTES;

pub(super) type Page = Arc<[u8; BLOB_PAGE_SIZE]>;

/// Largest buffer the kernel can allocate in one piece: a buddy block, less its header page.
pub(super) const MAX_CONTIGUOUS_BYTES: usize = BUDDY_MAX_BYTES - PAGE_SIZE;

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
pub(super) struct BlobEntry {
    /// Blob data, split into pages whose total allocation including
    /// the Arc header fits in 4 KiB.
    pub(super) pages: Vec<Option<Arc<[u8; BLOB_PAGE_SIZE]>>>,
    /// Shared contiguous snapshot for full reads via `get()`.
    pub(super) snapshot: Option<Arc<[u8]>>,
    /// Logical size of the blob.
    pub(super) len: usize,
    /// `true` if entry was modified and not yet written to disk.
    pub(super) dirty: bool,
    /// Changes with every modification of the content.
    pub(super) version: u64,
    /// Last access ticks.
    pub(super) last_accessed: u64,
    /// Number of accesses.
    access_count: u64,
}

impl BlobEntry {
    pub(super) fn new(data: Vec<u8>, now: u64) -> ExofsResult<Self> {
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

    pub(super) fn is_zero_slice(data: &[u8]) -> bool {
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

    pub(super) fn page_from_slice(data: &[u8]) -> ExofsResult<Option<Arc<[u8; BLOB_PAGE_SIZE]>>> {
        if Self::is_zero_slice(data) {
            return Ok(None);
        }
        let mut page = Self::zero_page()?;
        Arc::get_mut(&mut page).ok_or(ExofsError::InternalError)?[..data.len()]
            .copy_from_slice(data);
        Ok(Some(page))
    }

    pub(super) fn touch(&mut self, now: u64) {
        self.last_accessed = now;
        self.access_count = self.access_count.wrapping_add(1);
    }

    pub(super) fn len(&self) -> u64 {
        self.len as u64
    }

    pub(super) fn to_vec(&self) -> ExofsResult<Vec<u8>> {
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

    pub(super) fn materialize_snapshot(&mut self) -> ExofsResult<Arc<[u8]>> {
        if let Some(snapshot) = &self.snapshot {
            return Ok(Arc::clone(snapshot));
        }
        let data = self.to_vec()?;
        let snapshot: Arc<[u8]> = Arc::from(data.into_boxed_slice());
        self.snapshot = Some(Arc::clone(&snapshot));
        Ok(snapshot)
    }

    pub(super) fn read_range(&self, offset: usize, count: usize) -> ExofsResult<Vec<u8>> {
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
    pub(super) fn kept_pages(&self, offset: usize, end: usize) -> [Option<Page>; 2] {
        let kept = |at: usize| self.pages.get(at / BLOB_PAGE_SIZE).filter(|_| at % BLOB_PAGE_SIZE != 0).cloned().flatten();
        [kept(offset), kept(end)]
    }

    /// Installs all together the pages of [`changed_pages`]: until then, nothing has changed.
    pub(super) fn install(&mut self, offset: usize, end: usize, changed: Vec<Option<Page>>) -> ExofsResult<()> {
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
    pub(super) fn write_range(&mut self, offset: usize, bytes: &[u8]) -> ExofsResult<()> {
        let end = offset + bytes.len();
        let changed = changed_pages(self.kept_pages(offset, end), offset, bytes)?;
        self.install(offset, end, changed)
    }

    pub(super) fn resize(&mut self, new_len: usize) -> ExofsResult<()> {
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
pub(super) fn changed_pages(kept: [Option<Page>; 2], offset: usize, bytes: &[u8]) -> ExofsResult<Vec<Option<Page>>> {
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
