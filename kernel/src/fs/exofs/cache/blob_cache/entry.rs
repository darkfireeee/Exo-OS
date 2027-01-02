//! One content in memory: the pages that somebody has used, and those that are not on the disk yet.

use alloc::boxed::Box;
use crate::memory::utils::map::Map;
use alloc::vec::Vec;

use core::sync::atomic::{AtomicU64, Ordering};

use super::folder::FolderIndex;
use crate::fs::exofs::core::{ExofsError, ExofsResult};
use crate::fs::exofs::store::{Page, BLOCK};
use crate::memory::core::constants::{BUDDY_MAX_BYTES, PAGE_SIZE};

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

fn next_content_version() -> u64 {
    NEXT_VERSION.fetch_add(1, Ordering::Relaxed)
}

pub(super) fn blocks_of(len: usize) -> u64 {
    len.div_ceil(BLOCK) as u64
}

/// True if they are all zero.
pub(super) fn is_zero(bytes: &[u8]) -> bool {
    // By eight words: most pages that are not end at the first ones, and those that are have to be read whole.
    let (lines, rest) = bytes.as_chunks::<64>();
    let any = |line: &[u8; 64]| line.as_chunks::<8>().0.iter().fold(0, |any, word| any | u64::from_ne_bytes(*word));
    lines.iter().all(|line| any(line) == 0) && rest.iter().all(|&byte| byte == 0)
}

/// A page that is in memory.
pub(super) struct Slot {
    /// `None`: it is all zeros.
    pub page: Option<Page>,
    /// The disk does not have it.
    pub is_dirty: bool,
    /// Since the last time that somebody looked for pages to give up.
    was_used: bool,
}

pub(super) struct BlobEntry {
    pages: Map<u64, Slot>,
    /// How many of them are dirty.
    dirty_pages: u64,
    pub len: usize,
    /// Something has to be saved: pages, or the size.
    pub dirty: bool,
    /// Changes with every modification of the content.
    pub version: u64,
    /// Pages at the start that the disk has, and that still count: one of them that is not in `pages` has to be read. The
    /// others are zeros.
    kept: u64,
    /// The fewest pages that the content has had since it was frozen.
    low: u64,
    /// Where its names are, if this is a folder that somebody has used. It is then whole.
    pub folder: Option<Box<FolderIndex>>,
    pub was_used: bool,
    /// The pages that tasks have read, and are about to use: from the first one to before the second one. They do not leave.
    held: Vec<(u64, u64)>,
}

/// What a save writes of a content, and what tells later that it is this one that was saved.
pub struct Frozen {
    pub(super) id: crate::fs::exofs::core::BlobId,
    pub(super) version: u64,
    pub len: usize,
    /// Pages of the disk that still count, at the start.
    pub kept: u64,
    /// The others, in order. `None` for zeros.
    pub pages: Vec<(u64, Option<Page>)>,
}

/// Longest write in place.
pub(super) const IN_PLACE: usize = 16 << 10;

impl BlobEntry {
    pub fn new(data: &[u8], dirty: bool) -> ExofsResult<Self> {
        let mut entry = Self::of_the_disk(0);
        entry.len = data.len();
        for (index, piece) in data.chunks(BLOCK).enumerate() {
            let page = if is_zero(piece) { None } else { Some(Page::with(None, 0, piece)?) };
            entry.set(index as u64, page, dirty);
        }
        entry.dirty = dirty;
        Ok(entry)
    }

    /// A content that the disk has, of which nothing is here yet.
    pub fn of_the_disk(len: usize) -> Self {
        let blocks = blocks_of(len);
        Self {
            pages: Map::new(), dirty_pages: 0, len, dirty: false, version: next_content_version(), kept: blocks, low: blocks,
            folder: None, was_used: true, held: Vec::new(),
        }
    }

    /// Pages in memory.
    pub fn held(&self) -> u64 {
        self.pages.len() as u64
    }

    /// Counts its pages again. One that is not on the disk makes the content so.
    pub fn count_again(&mut self) {
        self.dirty_pages = self.pages.values().filter(|slot| slot.is_dirty).count() as u64;
        self.dirty |= self.dirty_pages != 0;
    }

    /// Pages that cannot leave the memory, unless they are saved.
    pub fn dirty_pages(&self) -> u64 {
        self.dirty_pages
    }

    pub(super) fn set(&mut self, index: u64, page: Option<Page>, is_dirty: bool) {
        self.dirty_pages += u64::from(is_dirty);
        if let Some(slot) = self.pages.get_mut(&index) {
            self.dirty_pages -= u64::from(slot.is_dirty);
            (slot.is_dirty, slot.was_used) = (is_dirty, true);
            slot.page = page;
        } else {
            self.pages.insert(index, Slot { page, is_dirty, was_used: true });
        }
    }

    /// A page of a clean content, read from the disk. Nothing happens if it is here: it may be newer.
    pub fn give(&mut self, index: u64, page: Option<Page>) {
        if index < self.kept && !self.pages.contains_key(&index) {
            self.set(index, page, false);
        }
    }

    /// `PagesAbsent` if it has to be read from the disk, `None` for zeros.
    pub(super) fn page(&mut self, index: u64) -> ExofsResult<Option<&Page>> {
        match self.pages.get_mut(&index) {
            Some(slot) => {
                slot.was_used = true;
                Ok(slot.page.as_ref())
            }
            None if index < self.kept => Err(ExofsError::PagesAbsent),
            None => Ok(None),
        }
    }

    /// The pages from `first` on, as many as `out` can have: as [`Self::page`] for each, that are found one after the other.
    pub(super) fn pages_from(&mut self, first: u64, out: &mut [Option<Page>]) -> ExofsResult<()> {
        if let [page] = out {
            *page = self.page(first)?.cloned();
            return Ok(());
        }
        let mut there = self.pages.range_mut(first..).peekable();
        for (index, page) in (first..).zip(out) {
            match there.next_if(|(at, _)| **at == index) {
                Some((_, slot)) => {
                    slot.was_used = true;
                    *page = slot.page.clone();
                }
                None if index < self.kept => return Err(ExofsError::PagesAbsent),
                None => *page = None,
            }
        }
        Ok(())
    }

    /// Same, without telling that it was used. For who knows that it is here.
    pub(super) fn page_here(&self, index: u64) -> Option<&Page> {
        self.pages.get(&index)?.page.as_ref()
    }

    /// The first pages of `first..end` that have to be read, all in a row. `None`: they are here. Some more if the page before
    /// them is here: whoever reads one page after the other will want the next ones.
    pub fn absent(&self, first: u64, end: u64) -> Option<(u64, u64)> {
        const MOST: u64 = 64;
        const AHEAD: u64 = 32;
        let is_absent = |index: &u64| !self.pages.contains_key(index);
        let end_here = end.min(self.kept);
        let start = match end_here.saturating_sub(first) {
            0 => return None,
            1 => Some(first).filter(is_absent)?,
            _ => {
                let in_a_row = (first..end_here).zip(self.pages.range(first..)).take_while(|(index, (at, _))| index == *at).count() as u64;
                Some(first + in_a_row).filter(|&start| start < end_here)?
            }
        };
        let is_next = start == 0 || !is_absent(&(start - 1));
        let wanted = (end - start).max(if is_next { AHEAD } else { 1 }).min(MOST);
        let count = (start..self.kept).take(wanted as usize).take_while(is_absent).count();
        Some((start, count as u64))
    }

    /// Makes a page ready to be changed in place: a copy takes its place if a save or a reader has it. After this,
    /// [`Self::page_to_change`] does not fail.
    pub(super) fn own(&mut self, index: u64) -> ExofsResult<()> {
        let is_there = self.page(index)?.is_some();
        let slot = self.pages.get_mut(&index).filter(|_| is_there);
        let Some(slot) = slot else {
            let is_dirty = self.pages.get(&index).is_some_and(|slot| slot.is_dirty);
            self.set(index, Some(Page::with(None, 0, &[])?), is_dirty);
            return Ok(());
        };
        if slot.page.as_mut().is_some_and(|page| page.alone().is_none()) {
            slot.page = Some(Page::with(slot.page.as_ref(), 0, &[])?);
        }
        Ok(())
    }

    /// The bytes of a page, that the disk will not have any more.
    pub(super) fn page_to_change(&mut self, index: u64) -> ExofsResult<&mut [u8; BLOCK]> {
        self.own(index)?;
        let slot = self.pages.get_mut(&index).ok_or(ExofsError::InternalError)?;
        self.dirty_pages += u64::from(!core::mem::replace(&mut slot.is_dirty, true));
        slot.page.as_mut().and_then(Page::alone).ok_or(ExofsError::InternalError)
    }

    fn has_changed(&mut self) {
        self.dirty = true;
        self.version = next_content_version();
    }

    /// For who has changed the pages by itself.
    pub(super) fn names_have_changed(&mut self, len: usize) {
        self.len = len;
        self.has_changed();
    }

    // ── Reading ──────────────────────────────────────────────────────────────

    /// The bytes from `offset` on, `count` at most. `PagesAbsent` if some have to be read first.
    pub fn read_range(&mut self, offset: usize, count: usize) -> ExofsResult<Vec<u8>> {
        let end = self.len.min(offset.saturating_add(count));
        if offset >= end {
            return Ok(Vec::new());
        }
        let mut out = contiguous_buffer(end - offset)?;
        for (index, from, size) in pieces(offset, end - offset) {
            match self.page(index)? {
                Some(page) => out.extend_from_slice(&page[from..from + size]),
                None => out.resize(out.len() + size, 0),
            }
        }
        Ok(out)
    }

    // ── Writing ──────────────────────────────────────────────────────────────

    /// The pages of which a write in `[offset, end)` keeps a part: the first one and the last one.
    pub fn partial_pages(&mut self, offset: usize, end: usize) -> ExofsResult<[Option<Page>; 2]> {
        let mut partial = |at: usize| if at % BLOCK == 0 { Ok(None) } else { self.page((at / BLOCK) as u64).map(|page| page.cloned()) };
        Ok([partial(offset)?, partial(end)?])
    }

    /// Installs all together the pages of [`changed_pages`]: until then, nothing has changed.
    pub fn install(&mut self, offset: usize, end: usize, changed: Vec<Option<Page>>) {
        for (index, page) in ((offset / BLOCK) as u64..).zip(changed) {
            self.set(index, page, true);
        }
        self.len = self.len.max(end);
        self.folder = None;
        self.has_changed();
    }

    /// Writes in the pages that are there. Nothing has changed if it fails: what it needs is made first.
    ///
    /// For a write of a few pages, that is over before the others miss the cache. See [`changed_pages`] for a longer one.
    pub fn write_in_place(&mut self, offset: usize, bytes: &[u8]) -> ExofsResult<()> {
        const PAGES: usize = IN_PLACE / BLOCK + 2;
        let first = (offset / BLOCK) as u64;
        let cut = |done: &mut usize, size: usize| {
            *done += size;
            &bytes[*done - size..*done]
        };
        let mut new: [Option<Page>; PAGES] = [const { None }; PAGES];
        let mut are_zeros = [false; PAGES];
        let mut done = 0;
        for (index, from, size) in pieces(offset, bytes.len()) {
            let piece = cut(&mut done, size);
            let is_whole = size == BLOCK;
            // A page that is written from end to end does not have to be read first.
            if !is_whole {
                self.page(index)?;
            }
            let page = self.pages.get_mut(&index).and_then(|slot| slot.page.as_mut());
            let is_empty = is_zero(piece);
            are_zeros[(index - first) as usize] = is_empty;
            let stays_zero = is_empty && (is_whole || page.is_none());
            let (is_alone, former) = match page {
                Some(page) => (page.alone().is_some(), Some(&*page)),
                None => (false, None),
            };
            if !stays_zero && !is_alone {
                new[(index - first) as usize] = Some(Page::with(former.filter(|_| !is_whole), from, piece)?);
            }
        }
        let mut done = 0;
        for (index, from, size) in pieces(offset, bytes.len()) {
            let piece = cut(&mut done, size);
            let is_empty = are_zeros[(index - first) as usize];
            let new = new[(index - first) as usize].take();
            let Some(slot) = self.pages.get_mut(&index) else {
                self.set(index, new.filter(|page| !is_empty || !is_zero(&page[..])), true);
                continue;
            };
            // The page stays where it is meanwhile: a fault of the kernel here must not leave zeros in its place, nor a page that
            // nobody saves.
            self.dirty_pages += u64::from(!slot.is_dirty);
            (slot.is_dirty, slot.was_used) = (true, true);
            if new.is_some() {
                slot.page = new;
            } else if let Some(content) = slot.page.as_mut().filter(|_| size != BLOCK || !is_empty).and_then(Page::alone) {
                content[from..from + size].copy_from_slice(piece);
            }
            // A page of zeros takes no room.
            if is_empty && (size == BLOCK || slot.page.as_ref().is_some_and(|page| is_zero(&page[..]))) {
                slot.page = None;
            }
        }
        self.len = self.len.max(offset + bytes.len());
        self.folder = None;
        self.has_changed();
        Ok(())
    }

    /// Changes the size: what is added is zeros. `PagesAbsent` if the page that is cut has to be read first.
    pub fn resize(&mut self, len: usize) -> ExofsResult<()> {
        if len < self.len {
            return self.cut_to(len);
        }
        self.len = len;
        self.folder = None;
        self.has_changed();
        Ok(())
    }

    /// Nothing stays beyond `len`, even if something has come there that `self.len` does not tell yet.
    pub(super) fn cut_to(&mut self, len: usize) -> ExofsResult<()> {
        let blocks = blocks_of(len);
        // The end of the last page must be zero if the content grows again.
        if len % BLOCK != 0 && self.page(blocks - 1)?.is_some() {
            self.page_to_change(blocks - 1)?[len % BLOCK..].fill(0);
        }
        let gone = self.pages.split_off(&blocks);
        self.dirty_pages = self.dirty_pages.saturating_sub(gone.values().filter(|slot| slot.is_dirty).count() as u64);
        self.cut(blocks);
        self.len = len;
        self.folder = None;
        self.has_changed();
        Ok(())
    }

    fn cut(&mut self, blocks: u64) {
        self.kept = self.kept.min(blocks);
        self.low = self.low.min(blocks);
    }

    /// Another content takes the place of this one, all of it new.
    pub(super) fn replace(&mut self, pages: Vec<Option<Page>>, len: usize) {
        // A fault of the kernel meanwhile leaves the former one, or this one.
        let pages: Map<u64, Slot> = (0..).zip(pages).map(|(index, page)| (index, Slot { page, is_dirty: true, was_used: true })).collect();
        self.folder = None;
        self.dirty_pages = pages.len() as u64;
        let former = core::mem::replace(&mut self.pages, pages);
        self.len = len;
        self.cut(blocks_of(len));
        self.has_changed();
        drop(former);
    }

    /// This one takes the place of a content that the disk may have.
    pub fn takes_the_place_of(&mut self, old: &mut BlobEntry) {
        // Nothing of the old one counts any more, and all of the new one is dirty.
        self.kept = 0;
        self.low = old.low.min(blocks_of(self.len));
        self.held = core::mem::take(&mut old.held);
    }

    // ── Saving ───────────────────────────────────────────────────────────────

    pub fn freeze(&mut self, id: crate::fs::exofs::core::BlobId) -> ExofsResult<Frozen> {
        let mut pages = Vec::new();
        pages.try_reserve_exact(self.dirty_pages as usize).map_err(|_| ExofsError::NoMemory)?;
        pages.extend(self.pages.iter().filter(|(_, slot)| slot.is_dirty).map(|(&index, slot)| (index, slot.page.clone())));
        self.low = blocks_of(self.len);
        Ok(Frozen { id, version: self.version, len: self.len, kept: self.kept, pages })
    }

    /// The disk has what was frozen. Pages that have changed since wait for the next save.
    pub fn is_saved(&mut self, frozen: &Frozen) {
        for (index, page) in &frozen.pages {
            let Some(slot) = self.pages.get_mut(index).filter(|slot| slot.is_dirty) else { continue };
            let is_same = match (&slot.page, page) {
                (Some(now), Some(saved)) => now.is(saved),
                (now, saved) => now.is_none() && saved.is_none(),
            };
            if is_same {
                slot.is_dirty = false;
                self.dirty_pages -= 1;
            }
        }
        self.kept = blocks_of(frozen.len).min(self.low);
        if self.version == frozen.version {
            self.dirty = false;
        }
    }

    // ── Leaving ──────────────────────────────────────────────────────────────

    /// Gives up to `wanted` pages up, from the page `from` on: those that the disk has, and that nobody has used since the
    /// last time. Returns where to go on, `None` at the end.
    pub fn give_up(&mut self, from: u64, wanted: u64) -> Option<u64> {
        const AT_ONCE: usize = 256;
        if self.folder.is_some() {
            // All of it, or nothing.
            if self.dirty || self.is_held() || core::mem::replace(&mut self.was_used, false) {
                return None;
            }
            self.folder = None;
            self.pages.clear();
            return None;
        }
        let (kept, mut left, mut next) = (self.kept, wanted, None);
        let held = &self.held;
        let is_held = |index: u64| held.iter().any(|&(first, end)| (first..end).contains(&index));
        let mut gone: Vec<u64> = Vec::new();
        for (seen, (&index, slot)) in self.pages.range_mut(from..).enumerate() {
            if seen == AT_ONCE || left == 0 {
                next = Some(index);
                break;
            }
            let stays = slot.is_dirty || index >= kept || is_held(index) || core::mem::replace(&mut slot.was_used, false);
            // Without memory to note it, it stays.
            if !stays && gone.try_reserve(1).is_ok() {
                gone.push(index);
                left -= 1;
            }
        }
        gone.iter().for_each(|index| drop(self.pages.remove(index)));
        next
    }

    /// See `BlobCache::hold`.
    pub fn hold(&mut self, pages: (u64, u64)) -> ExofsResult<()> {
        self.held.try_reserve(1).map_err(|_| ExofsError::NoMemory)?;
        self.held.push(pages);
        Ok(())
    }

    pub fn let_go(&mut self, pages: (u64, u64)) {
        if let Some(i) = self.held.iter().position(|held| *held == pages) {
            self.held.swap_remove(i);
        }
    }

    pub fn is_held(&self) -> bool {
        !self.held.is_empty()
    }

    /// True if nothing is lost when it leaves.
    pub fn is_only_a_copy(&self) -> bool {
        !self.dirty && !self.is_held() && self.pages.is_empty() && self.kept == blocks_of(self.len)
    }

    #[cfg(test)]
    pub fn all_pages(&self) -> impl Iterator<Item = (u64, Option<&Page>)> {
        self.pages.iter().map(|(&index, slot)| (index, slot.page.as_ref()))
    }
}

/// The parts of `[offset, offset + count)` in each page: its number, where the part starts there, and its size.
pub(super) fn pieces(offset: usize, count: usize) -> impl Iterator<Item = (u64, usize, usize)> {
    let mut done = 0;
    core::iter::from_fn(move || {
        let (page, from) = ((offset + done) / BLOCK, (offset + done) % BLOCK);
        let size = (count - done).min(BLOCK - from);
        done += size;
        (size != 0).then_some((page as u64, from, size))
    })
}

/// The pages of a blob once `bytes`, that are not empty, are written at `offset`. `partial`: see
/// [`BlobEntry::partial_pages`]. None of this needs the cache.
pub(super) fn changed_pages(partial: [Option<Page>; 2], offset: usize, bytes: &[u8]) -> ExofsResult<Vec<Option<Page>>> {
    let mut changed = contiguous_buffer(bytes.len() / BLOCK + 2)?;
    let mut done = 0;
    for (_, from, size) in pieces(offset, bytes.len()) {
        let piece = &bytes[done..done + size];
        done += size;
        // The same page if the write is inside a single one.
        let former = if from != 0 { &partial[0] } else if size != BLOCK { &partial[1] } else { &None };
        let is_empty = is_zero(piece);
        changed.push(match former {
            None if is_empty => None,
            former => Some(Page::with(former.as_ref(), from, piece)?).filter(|page| !is_empty || !is_zero(&page[..])),
        });
    }
    Ok(changed)
}
