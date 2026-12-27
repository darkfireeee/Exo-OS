//! A content that does not change any more: what a save writes, and what a reader holds.

use alloc::sync::Arc;
use alloc::vec::Vec;

use crate::fs::exofs::core::blob_id::BlobIdHasher;
use crate::fs::exofs::core::{BlobId, ExofsError, ExofsResult};

// ─────────────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
use crate::fs::exofs::test_support::TestUnwrapExt;
use super::entry::{BLOB_PAGE_SIZE, BlobEntry, Page, contiguous_buffer};

// ─────────────────────────────────────────────────────────────────────────────
// BlobPageWriter
// ─────────────────────────────────────────────────────────────────────────────

/// Content of a blob received piece by piece, in order, and kept in cache pages: a file
/// larger than the biggest allocation of the kernel can only be read from the disk this way.
pub struct BlobPageWriter {
    pub(super) pages: Vec<Option<Arc<[u8; BLOB_PAGE_SIZE]>>>,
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

    pub(super) fn into_entry(mut self, now: u64) -> ExofsResult<BlobEntry> {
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
    pub(super) id: BlobId,
    pub(super) version: u64,
    pub(super) len: usize,
    pub(super) pages: Vec<Option<Arc<[u8; BLOB_PAGE_SIZE]>>>,
}

impl BlobSnapshot {
    pub(super) fn of(id: BlobId, entry: &BlobEntry) -> ExofsResult<Self> {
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
    pub(super) pages: [Option<Page>; Self::MOST],
    /// Of the first page.
    start: usize,
    pub(super) len: usize,
}

impl BlobPieces {
    const MOST: usize = 17;
    /// It has all the bytes asked for, up to this many.
    pub const SIZE: usize = (Self::MOST - 1) * BLOB_PAGE_SIZE;

    pub(super) fn of(entry: &BlobEntry, offset: usize, count: usize) -> Self {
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
