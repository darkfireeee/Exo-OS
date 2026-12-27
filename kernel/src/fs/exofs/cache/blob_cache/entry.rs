//! One content in memory, page by page.

use alloc::boxed::Box;
use alloc::sync::Arc;
use alloc::vec::Vec;

use core::sync::atomic::{AtomicU64, Ordering};

use crate::fs::exofs::core::{ExofsError, ExofsResult};
use crate::memory::core::constants::{BUDDY_MAX_BYTES, PAGE_SIZE};
use super::folder::FolderIndex;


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
    /// Where its names are, if this is a folder that somebody has used.
    pub(super) folder: Option<Box<FolderIndex>>,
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
            folder: None,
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
        let (words, rest) = data.as_chunks::<8>();
        words.iter().all(|word| u64::from_ne_bytes(*word) == 0) && rest.iter().all(|&byte| byte == 0)
    }

    /// A new page with `piece` at `from`, and what `former` has around it, or zeros. Fails without stopping the kernel when
    /// memory runs out.
    fn page_with(former: Option<&[u8; BLOB_PAGE_SIZE]>, from: usize, piece: &[u8]) -> ExofsResult<Page> {
        let end = from.checked_add(piece.len()).filter(|&end| end <= BLOB_PAGE_SIZE).ok_or(ExofsError::InvalidArgument)?;
        let mut page = Arc::<[u8; BLOB_PAGE_SIZE]>::try_new_uninit().map_err(|_| ExofsError::NoMemory)?;
        let place = Arc::get_mut(&mut page).ok_or(ExofsError::InternalError)?.as_mut_ptr().cast::<u8>();
        // SAFETY: `place` is a page that nobody else has. The three parts, all inside of it, write each of its bytes once:
        // `0..from`, `from..end` and `end..BLOB_PAGE_SIZE`.
        unsafe {
            place.add(from).copy_from_nonoverlapping(piece.as_ptr(), piece.len());
            match former {
                Some(former) => {
                    place.copy_from_nonoverlapping(former.as_ptr(), from);
                    place.add(end).copy_from_nonoverlapping(former.as_ptr().add(end), BLOB_PAGE_SIZE - end);
                }
                None => {
                    place.write_bytes(0, from);
                    place.add(end).write_bytes(0, BLOB_PAGE_SIZE - end);
                }
            }
            Ok(page.assume_init())
        }
    }

    /// The bytes of a page, to be changed in place: of a copy if a save or a reader holds this one.
    pub(super) fn page_to_change(page: &mut Option<Page>) -> ExofsResult<&mut [u8; BLOB_PAGE_SIZE]> {
        if !page.as_mut().is_some_and(|page| Arc::get_mut(page).is_some()) {
            *page = Some(Self::page_with(page.as_deref(), 0, &[])?);
        }
        page.as_mut().and_then(Arc::get_mut).ok_or(ExofsError::InternalError)
    }

    pub(super) fn page_from_slice(data: &[u8]) -> ExofsResult<Option<Page>> {
        if Self::is_zero_slice(data) { Ok(None) } else { Self::page_with(None, 0, data).map(Some) }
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

    pub(super) fn ensure_page(&mut self, page_idx: usize) -> ExofsResult<()> {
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
        (self.snapshot, self.folder) = (None, None);
        self.version = next_content_version();
        Ok(())
    }

    /// Writes in the pages that are there. Nothing has changed if it fails: what it needs is made first.
    ///
    /// For a write of a few pages, that is over before the others miss the cache. See [`changed_pages`] for a longer one.
    pub(super) fn write_in_place(&mut self, offset: usize, bytes: &[u8]) -> ExofsResult<()> {
        const PAGES: usize = BlobEntry::IN_PLACE / BLOB_PAGE_SIZE + 2;
        let end = offset + bytes.len();
        let first = offset / BLOB_PAGE_SIZE;
        self.ensure_page((end - 1) / BLOB_PAGE_SIZE)?;
        // Each piece: its page, where it goes there, and its bytes.
        let pieces = || {
            let mut done = 0;
            core::iter::from_fn(move || {
                let at = offset + done;
                let from = at % BLOB_PAGE_SIZE;
                let piece = &bytes[done..(done + BLOB_PAGE_SIZE - from).min(bytes.len())];
                done += piece.len();
                (!piece.is_empty()).then_some((at / BLOB_PAGE_SIZE, from, piece))
            })
        };
        let mut new: [Option<Page>; PAGES] = [const { None }; PAGES];
        for (index, from, piece) in pieces() {
            let page = &mut self.pages[index];
            let is_whole = piece.len() == BLOB_PAGE_SIZE;
            if !(page.as_mut().is_some_and(|page| Arc::get_mut(page).is_some()) || BlobEntry::is_zero_slice(piece) && (is_whole || page.is_none())) {
                new[index - first] = Some(Self::page_with(page.as_deref(), from, piece)?);
            }
        }
        for (index, from, piece) in pieces() {
            let page = &mut self.pages[index];
            match new[index - first].take() {
                Some(new) => *page = Some(new),
                None => {
                    if let Some(content) = page.as_mut().and_then(Arc::get_mut) {
                        content[from..from + piece.len()].copy_from_slice(piece);
                    }
                }
            }
            // A page of zeros takes no room.
            if BlobEntry::is_zero_slice(piece) && (piece.len() == BLOB_PAGE_SIZE || page.as_ref().is_some_and(|page| BlobEntry::is_zero_slice(&page[..]))) {
                *page = None;
            }
        }
        self.len = self.len.max(end);
        (self.snapshot, self.folder) = (None, None);
        self.version = next_content_version();
        Ok(())
    }

    /// Longest write in place.
    pub(super) const IN_PLACE: usize = 16 << 10;

    #[cfg(test)]
    pub(super) fn write_range(&mut self, offset: usize, bytes: &[u8]) -> ExofsResult<()> {
        let end = offset + bytes.len();
        let changed = changed_pages(self.kept_pages(offset, end), offset, bytes)?;
        self.install(offset, end, changed)
    }

    pub(super) fn resize(&mut self, new_len: usize) -> ExofsResult<()> {
        self.version = next_content_version();
        self.folder = None;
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
        let is_empty = BlobEntry::is_zero_slice(piece);
        let page = match former {
            None if is_empty => None,
            former => Some(BlobEntry::page_with(former.as_deref(), from, piece)?).filter(|page| !is_empty || !BlobEntry::is_zero_slice(&page[..])),
        };
        changed.push(page);
        copied += size;
    }
    Ok(changed)
}
