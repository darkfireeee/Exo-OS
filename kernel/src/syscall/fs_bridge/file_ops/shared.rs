//! Pages of files that several programs have in their memory.

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::vec::Vec;
use core::mem::size_of;
use spin::Mutex;

use crate::memory::core::Frame;
use crate::memory::virt::vma::FilePage;

use crate::fs::exofs::cache::BLOB_CACHE;
use crate::fs::exofs::core::{BlobId, ExofsError};
use crate::fs::exofs::syscall::object_fd::{open_flags, OBJECT_TABLE};
use crate::fs::exofs::syscall::{blob_load, blob_names};
use crate::syscall::validation::{copy_from_user, copy_to_user, read_user_typed, write_user_typed};
use super::super::{FsBridgeError, Ordering, exofs_to_bridge_error};
use super::blobs::{blob_len, read_with_memory};

#[derive(Clone, Copy)]
pub struct SharedBlobPage {
    pub blob_id: BlobId,
    pub page_idx: u64,
    pub frame: crate::memory::core::Frame,
    pub first_mapper_pid: u32,
    pub multi_mapped: bool,
    /// How many areas show it. Without any, it goes back to the machine.
    pub users: u32,
}

/// Pages of a file that an area of a program shows. The last one lets them go.
pub(super) struct PagesInUse {
    pub(super) blob: BlobId,
    pub(super) first: u64,
    /// Pages from `first` on, taken when the file was mapped.
    pub(super) count: u64,
    /// Those that were touched since.
    pub(super) later: Mutex<BTreeSet<u64>>,
    pub(super) mapper: u32,
    /// Whether what is written there goes to the file.
    pub(super) _writer: Option<Writer>,
}

/// Files that somebody may change through their memory, without any call, and by how many areas.
static WRITTEN_IN_MEMORY: Mutex<BTreeMap<BlobId, u32>> = Mutex::new(BTreeMap::new());

/// One area of memory that may change a file.
pub(super) struct Writer(BlobId);

impl Writer {
    pub(super) fn new(blob: BlobId) -> Self {
        *WRITTEN_IN_MEMORY.lock().entry(blob).or_insert(0) += 1;
        Self(blob)
    }
}

impl Drop for Writer {
    fn drop(&mut self) {
        let mut all = WRITTEN_IN_MEMORY.lock();
        let left = all.get_mut(&self.0).map_or(0, |count| {
            *count -= 1;
            *count
        });
        if left == 0 {
            all.remove(&self.0);
            drop(all);
            // Now it can be known what the file is.
            crate::security::activity::files::closed(&self.0);
        }
    }
}

pub fn is_written_in_memory(blob: &BlobId) -> bool {
    WRITTEN_IN_MEMORY.lock().contains_key(blob)
}

impl PagesInUse {
    /// Pages of the area that start at `first`, of a file of `len` bytes, that are taken at once: the others
    /// come when they are touched, so that one call neither lasts long nor takes what the file does not have.
    pub(super) fn at_once(area: u64, first: u64, len: u64) -> u64 {
        const MOST: u64 = 4096;
        area.min(len.div_ceil(4096).saturating_sub(first)).min(MOST)
    }

    fn holds(&self, index: u64) -> bool {
        (self.first..self.first + self.count).contains(&index) || self.later.lock().contains(&index)
    }
}

/// Pages that nobody uses any more: they are written in their file, then given back, by the next one who maps a file or saves.
static UNUSED: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

/// Files whose pages somebody is reading, without the table: these pages stay.
static BEING_SAVED: Mutex<Vec<BlobId>> = Mutex::new(Vec::new());

pub(super) struct Saving(pub(super) BlobId);

impl Drop for Saving {
    fn drop(&mut self) {
        let mut all = BEING_SAVED.lock();
        if let Some(place) = all.iter().position(|blob| *blob == self.0) {
            all.swap_remove(place);
        }
    }
}

impl Drop for PagesInUse {
    fn drop(&mut self) {
        let mut table = SHARED_BLOB_FRAMES.lock();
        let let_go = |page: &mut SharedBlobPage| {
            page.users = page.users.saturating_sub(1);
            if page.users == 0 {
                UNUSED.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
            }
        };
        table.0.range_mut((self.blob, self.first)..(self.blob, self.first + self.count)).for_each(|(_, page)| let_go(page));
        for &index in self.later.lock().iter() {
            if let Some(page) = table.0.get_mut(&(self.blob, index)) {
                let_go(page);
            }
        }
    }
}

impl crate::memory::virt::vma::FilePages for PagesInUse {
    /// Never asked: the pages of an area that is shared are those of the table, see `shared_page`.
    fn fill(&self, offset: u64, page: &mut [u8; 4096]) {
        page.fill(0);
        if let Ok(bytes) = read_with_memory(&self.blob, offset as usize, page.len()) {
            page[..bytes.len()].copy_from_slice(&bytes);
        }
    }

    fn shared_page(&self, offset: u64, give: &dyn Fn() -> Option<Frame>) -> FilePage {
        let index = offset / 4096;
        if blob_len(&self.blob).map_or(true, |len| offset >= len as u64) {
            return FilePage::PastTheEnd;
        }
        if self.holds(index) {
            return match SHARED_BLOB_FRAMES.lock().0.get(&(self.blob, index)) {
                Some(page) => FilePage::Here(page.frame),
                None => FilePage::PastTheEnd,
            };
        }
        match get_or_alloc_shared_blob_frame(self.blob, index, self.mapper, give) {
            Ok(frame) => {
                self.later.lock().insert(index);
                FilePage::Here(frame)
            }
            Err(_) => FilePage::NoMemory,
        }
    }

    fn shared_content(&self) -> Option<([u8; 32], bool)> {
        Some((self.blob.0, self._writer.is_some()))
    }

    fn held_pages(&self) -> u64 {
        self.count + self.later.lock().len() as u64
    }
}

/// What an area shows that already was there with the kernel before this one: its pages come from the file when they are touched.
pub fn shown_again(blob: BlobId, is_writer: bool, mapper: u32) -> alloc::sync::Arc<dyn crate::memory::virt::vma::FilePages> {
    let writer = is_writer.then(|| Writer::new(blob));
    alloc::sync::Arc::new(PagesInUse { blob, first: 0, count: 0, later: Mutex::default(), mapper, _writer: writer })
}

/// Gives back the pages that no program shows any more. What was written in them is in the file first.
pub(super) fn let_go_of_unused_pages() {
    use core::sync::atomic::Ordering;
    if UNUSED.load(Ordering::Relaxed) == 0 {
        return;
    }
    UNUSED.store(0, Ordering::Relaxed);
    let mut blobs: Vec<BlobId> = Vec::new();
    for page in SHARED_BLOB_FRAMES.lock().0.values().filter(|page| page.users == 0) {
        // In the order of the files.
        if blobs.last() != Some(&page.blob_id) && blobs.try_reserve(1).is_ok() {
            blobs.push(page.blob_id);
        }
    }
    for blob in blobs {
        // Without its file, a page has no content that anybody could ask for.
        let is_gone = matches!(blob_len(&blob), Err(ExofsError::BlobNotFound));
        if !is_gone && sync_shared_frames_to_blob(&blob).is_err() {
            // Not written: it stays, until the next time.
            UNUSED.fetch_add(1, Ordering::Relaxed);
            continue;
        }
        let mut table = SHARED_BLOB_FRAMES.lock();
        if BEING_SAVED.lock().contains(&blob) {
            UNUSED.fetch_add(1, Ordering::Relaxed);
            continue;
        }
        let unused: Vec<u64> = table.of(&blob).filter(|page| page.users == 0).map(|page| page.page_idx).collect();
        for page in unused.iter().filter_map(|&index| table.0.remove(&(blob, index))) {
            // One page, taken alone: the allocator has no reason to refuse it.
            let _is_back = crate::memory::physical::allocator::buddy::free_pages(page.frame, 0).is_ok();
        }
    }
}

/// Pages of files that programs show in their memory, by file and by place. There may be as many as the machine has: nothing
/// goes through all of them for one file.
pub struct SharedFrames(pub(super) BTreeMap<(BlobId, u64), SharedBlobPage>);

pub static SHARED_BLOB_FRAMES: Mutex<SharedFrames> = Mutex::new(SharedFrames(BTreeMap::new()));

impl SharedFrames {
    /// Those of one file, the first one first.
    pub fn of(&self, blob: &BlobId) -> impl Iterator<Item = &SharedBlobPage> {
        self.0.range((*blob, 0)..=(*blob, u64::MAX)).map(|(_, page)| page)
    }

    pub fn has_any_of(&self, blob: &BlobId) -> bool {
        self.of(blob).next().is_some()
    }

    #[cfg(test)]
    pub fn add(&mut self, page: SharedBlobPage) {
        self.0.insert((page.blob_id, page.page_idx), page);
    }

    #[cfg(test)]
    pub fn clear(&mut self) {
        self.0.clear();
    }
}

/// Kernel address of the first byte of a physical page.
#[cfg(not(test))]
pub(super) fn page_address(frame: crate::memory::core::Frame) -> *mut u8 {
    crate::memory::core::phys_to_virt(frame.start_address()).as_u64() as *mut u8
}

/// Unit tests have no physical memory: the frame holds the address of an ordinary page.
#[cfg(test)]
pub(super) fn page_address(frame: crate::memory::core::Frame) -> *mut u8 {
    frame.start_address().as_u64() as *mut u8
}

pub fn get_or_alloc_shared_blob_frame(
    blob_id: BlobId,
    page_idx: u64,
    mapper_pid: u32,
    give: &dyn Fn() -> Option<Frame>,
) -> Result<Frame, crate::memory::virt::mmap::MmapError> {
    use crate::memory::virt::mmap::MmapError;

    let offset = (page_idx as usize).saturating_mul(4096);
    let (mut table, content) = loop {
        // Before the lock is taken, since it may take long.
        let first = blob_load::read_at(&blob_id, offset, 4096);
        let exists = match first {
            Err(ExofsError::BlobNotFound) => false,
            first => first.map(|_| true).map_err(|_| MmapError::AllocFailed)?,
        };
        let mut table = SHARED_BLOB_FRAMES.lock();
        if let Some(entry) = table.0.get_mut(&(blob_id, page_idx)) {
            if mapper_pid != 0 && entry.first_mapper_pid != 0 && entry.first_mapper_pid != mapper_pid {
                entry.multi_mapped = true;
            } else if entry.first_mapper_pid == 0 {
                entry.first_mapper_pid = mapper_pid;
            }
            entry.users += 1;
            return Ok(entry.frame);
        }
        // Under the lock: a `write` made from now on also updates the page. An error stops
        // here, because a page of zeros would later be written back into the file.
        match BLOB_CACHE.read_at(&blob_id, offset, 4096) {
            Ok(content) => break (table, content),
            // Left the cache just after it was loaded: again.
            Err(ExofsError::BlobNotFound | ExofsError::PagesAbsent) if exists => {}
            Err(ExofsError::BlobNotFound) => break (table, Vec::new()),
            Err(_) => return Err(MmapError::AllocFailed),
        }
    };

    // A page full of zeros. None when only those of the kernel are left.
    let frame = give().ok_or(MmapError::AllocFailed)?;

    if !content.is_empty() {
        // SAFETY: `page_address` points to a freshly allocated 4 KiB frame in the physmap.
        unsafe {
            core::ptr::copy_nonoverlapping(content.as_ptr(), page_address(frame), content.len().min(4096));
        }
    }

    table.0.insert((blob_id, page_idx), SharedBlobPage {
        blob_id,
        page_idx,
        frame,
        first_mapper_pid: mapper_pid,
        multi_mapped: false,
        users: 1,
    });
    Ok(frame)
}

/// Brings into a file what programs changed through its shared mappings. Bytes past the
/// end of the file are not part of it.
pub fn sync_shared_frames_to_blob(blob_id: &BlobId) -> Result<(), FsBridgeError> {
    let (pages, _saving) = {
        let table = SHARED_BLOB_FRAMES.lock();
        let mut pages: Vec<(u64, crate::memory::core::Frame)> = Vec::new();
        for page in table.of(blob_id) {
            pages.try_reserve(1).map_err(|_| FsBridgeError::NoMemory)?;
            pages.push((page.page_idx, page.frame));
        }
        if pages.is_empty() {
            return Ok(());
        }
        // Said before the table is free: from then on, somebody else may look for pages to give back.
        let mut all = BEING_SAVED.lock();
        all.try_reserve(1).map_err(|_| FsBridgeError::NoMemory)?;
        all.push(*blob_id);
        (pages, Saving(*blob_id))
    };
    let len = blob_len(blob_id).map_err(exofs_to_bridge_error)?;
    for (page_idx, frame) in pages {
        let start = (page_idx as usize).saturating_mul(4096);
        if start >= len {
            continue;
        }
        // SAFETY: a pinned 4 KiB physical frame, mapped in the kernel physmap.
        let page = unsafe { core::slice::from_raw_parts(page_address(frame), 4096) };
        let page = &page[..(len - start).min(4096)];
        let current =
            blob_load::read_at(blob_id, start, page.len()).map_err(exofs_to_bridge_error)?;
        // Writing it anyway would make every mapped file look changed at each save.
        if current != page {
            blob_load::write_at(*blob_id, start, page).map_err(exofs_to_bridge_error)?;
        }
    }
    Ok(())
}

/// Same for every file, before a save. Pseudo files are never saved. A file that cannot
/// be brought up to date does not prevent the others: the error is returned at the end.
pub fn sync_all_shared_frames() -> Result<(), FsBridgeError> {
    let_go_of_unused_pages();
    let mut blobs: Vec<BlobId> = Vec::new();
    {
        let table = SHARED_BLOB_FRAMES.lock();
        for page in table.0.values().filter(|p| !p.blob_id.is_volatile()) {
            // In the order of the files.
            if blobs.last() != Some(&page.blob_id) {
                blobs.try_reserve(1).map_err(|_| FsBridgeError::NoMemory)?;
                blobs.push(page.blob_id);
            }
        }
    }
    blobs
        .iter()
        .map(sync_shared_frames_to_blob)
        .fold(Ok(()), |all, one| all.and(one))
}

/// Clears what lies past the new end of a file in its shared mappings: otherwise the old
/// content would come back if the file gets longer again.
pub fn cut_shared_frames(blob_id: &BlobId, len: usize) {
    let table = SHARED_BLOB_FRAMES.lock();
    for page in table.of(blob_id) {
        let start = (page.page_idx as usize).saturating_mul(4096);
        let keep = len.saturating_sub(start).min(4096);
        // SAFETY: a pinned 4 KiB physical frame, mapped in the kernel physmap; `keep` is
        // at most its size.
        unsafe { core::ptr::write_bytes(page_address(page.frame).add(keep), 0, 4096 - keep) };
    }
}

pub fn sync_blob_write_to_shared_frames(blob_id: &BlobId, start: usize, bytes: &[u8]) {
    if bytes.is_empty() {
        return;
    }
    let end = start.saturating_add(bytes.len());
    let table = SHARED_BLOB_FRAMES.lock();
    let (first, last) = ((start / 4096) as u64, (end / 4096) as u64);
    for (_, entry) in table.0.range((*blob_id, first)..=(*blob_id, last)) {
        let page_start = (entry.page_idx as usize).saturating_mul(4096);
        let page_end = page_start.saturating_add(4096);
        let overlap_start = start.max(page_start);
        let overlap_end = end.min(page_end);
        if overlap_start < overlap_end {
            let src_off = overlap_start - start;
            let dst_off = overlap_start - page_start;
            let copy_len = overlap_end - overlap_start;
            // SAFETY: `dst_off + copy_len` is within the 4 KiB frame in the kernel physmap.
            unsafe {
                let dst = page_address(entry.frame).add(dst_off);
                core::ptr::copy_nonoverlapping(bytes[src_off..].as_ptr(), dst, copy_len);
            }
        }
    }
}

#[cfg(test)]
mod at_once_tests {
    use super::PagesInUse;

    /// One call maps a file of one byte on 16 GiB: it takes one page, not the memory of the machine.
    #[test]
    fn a_mapping_takes_at_once_no_more_than_the_file_holds() {
        const HUGE: u64 = 1 << 22;
        assert_eq!(PagesInUse::at_once(HUGE, 0, 1), 1);
        assert_eq!(PagesInUse::at_once(HUGE, 1, 4096), 0);
        assert_eq!(PagesInUse::at_once(HUGE, 0, 0), 0);
        assert_eq!(PagesInUse::at_once(2, 0, 1 << 30), 2);
        assert_eq!(PagesInUse::at_once(HUGE, 0, 1 << 34), 4096);
    }
}
