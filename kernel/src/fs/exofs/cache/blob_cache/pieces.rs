//! Some bytes of a content for who reads them, without copying them.

use super::entry::{pieces, BlobEntry};
use crate::fs::exofs::core::ExofsResult;
use crate::fs::exofs::store::{Page, BLOCK};

/// The bytes of a blob that follow a place. What changes later is not seen, and the cache may be used by others meanwhile: a
/// page that somebody has is never changed (`BlobEntry::own`).
pub struct BlobPieces {
    pages: [Option<Page>; Self::MOST],
    /// Of the first page.
    start: usize,
    len: usize,
}

impl BlobPieces {
    const MOST: usize = 17;
    /// It has all the bytes asked for, up to this many.
    pub const SIZE: usize = (Self::MOST - 1) * BLOCK;

    pub(super) fn of(entry: &mut BlobEntry, offset: usize, count: usize) -> ExofsResult<Self> {
        let len = entry.len.saturating_sub(offset).min(count).min(Self::SIZE);
        let mut pages = [const { None }; Self::MOST];
        for ((index, ..), page) in pieces(offset, len).zip(&mut pages) {
            *page = entry.page(index)?.cloned();
        }
        Ok(Self { pages, start: offset % BLOCK, len })
    }

    pub fn len(&self) -> usize {
        self.len
    }

    /// Calls `take` with each piece and its place, until it says no. True if it has taken all of them.
    pub fn each(&self, mut take: impl FnMut(usize, &[u8]) -> bool) -> bool {
        static HOLE: [u8; BLOCK] = [0; BLOCK];
        let mut done = 0;
        pieces(self.start, self.len).all(|(index, from, size)| {
            let page = self.pages[index as usize].as_deref().unwrap_or(&HOLE);
            done += size;
            take(done - size, &page[from..from + size])
        })
    }
}
