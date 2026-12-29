//! blob_load.rs — Using contents that may have to be read from the disk first.
//!
//! The cache has the pages that somebody has used. Here, what it lacks is read, and only that. Between the moment a task finds
//! that a page is missing and the moment it has read it, another one may change it, and even save it: a page read from the disk
//! never replaces a newer one (`BlobCache::give_pages`). In the same way, pages may leave the cache at any time once saved:
//! every access starts again if they did.
//!
//! A processor that shares the kernel reads nothing from the disk: it gets `PagesAbsent`, and starts again alone.

use alloc::vec::Vec;

use super::saving::{save_and_wait, save_to_make_room};
use crate::arch::x86_64::smp::kernel_lock::{self, shares_now};
use crate::fs::exofs::cache::blob_cache::{BlobPieces, BLOB_CACHE};
use crate::fs::exofs::core::{BlobId, ExofsError, ExofsResult};
use crate::fs::exofs::store::{self, Page, BLOCK};

/// Makes a content known to the cache, without reading it. `false` if it exists neither there nor on the disk.
pub(crate) fn load_into_cache(blob: &BlobId) -> ExofsResult<bool> {
    if BLOB_CACHE.contains(blob) {
        return Ok(true);
    }
    if shares_now() {
        return Err(ExofsError::PagesAbsent);
    }
    let Some(store) = store::mounted()? else { return Ok(BLOB_CACHE.contains(blob)) };
    loop {
        let Some(found) = store.content(blob) else { return Ok(BLOB_CACHE.contains(blob)) };
        if BLOB_CACHE.know(*blob, found.0 as usize, || store.content(blob) == Some(found))? {
            return Ok(true);
        }
    }
}

/// What a caller does now and then to let other tasks run. `None` if nobody else may change anything meanwhile.
pub(crate) type Pause<'a> = Option<&'a dyn Fn()>;

/// Reads the pages of `[offset, offset + count)` that are not here. Calls `pause` between two requests to the disk.
fn read_pages(blob: &BlobId, offset: usize, count: usize, pause: Pause) -> ExofsResult<()> {
    let Some(store) = store::mounted()? else { return Err(ExofsError::IoError) };
    while let Some((first, count)) = BLOB_CACHE.absent(blob, offset, count) {
        let Some(found) = store.content(blob) else { return Err(ExofsError::IoError) };
        let mut pages: Vec<Option<Page>> = Vec::new();
        pages.try_reserve_exact(count as usize).map_err(|_| ExofsError::NoMemory)?;
        pages.resize(count as usize, None);
        // The state of the disk and its driver have a lock each. The others have the kernel while this one waits.
        match pause {
            Some(_) => kernel_lock::with_others(|| store.read(blob, first, &mut pages)),
            None => store.read(blob, first, &mut pages),
        }?;
        BLOB_CACHE.give_pages(blob, first, pages, || store.content(blob) == Some(found))?;
        pause.inspect(|pause| pause());
    }
    Ok(())
}

/// Part of a content: where it starts, and its size.
type Part<'a> = (&'a BlobId, usize, usize);

/// Runs `act` on the cache, after what it needs is read: the pages of these parts.
fn with_pages<T>(parts: &[Part], pause: Pause, mut act: impl FnMut() -> ExofsResult<T>) -> ExofsResult<T> {
    /// Others may write, save and remove the same content again and again.
    const TURNS: usize = 1000;
    /// Writers do not fill the whole memory. The pages that programs share can.
    const SAVES: usize = 4;
    let mut saves = 0;
    let mut held = [const { None }; 2];
    for _ in 0..TURNS {
        match act() {
            Err(ExofsError::BlobNotFound | ExofsError::PagesAbsent) if shares_now() => return Err(ExofsError::PagesAbsent),
            Err(ExofsError::BlobNotFound) => {
                for (blob, ..) in parts {
                    if !load_into_cache(blob)? {
                        return Err(ExofsError::BlobNotFound);
                    }
                }
            }
            Err(ExofsError::PagesAbsent) => {}
            result => return result,
        }
        // What is read now stays until it is used.
        for (&(blob, offset, count), held) in parts.iter().zip(&mut held) {
            if held.is_none() {
                *held = BLOB_CACHE.hold(blob, offset, count)?;
            }
        }
        match parts.iter().try_for_each(|&(blob, offset, count)| read_pages(blob, offset, count, pause)) {
            Err(ExofsError::NoSpace) if saves < SAVES && save_to_make_room() => saves += 1,
            read => read?,
        }
    }
    Err(ExofsError::NoMemory)
}

/// Runs `act`, that needs all of these contents.
pub(crate) fn with_all<T, const N: usize>(blobs: [&BlobId; N], act: impl FnMut() -> ExofsResult<T>) -> ExofsResult<T> {
    with_pages(&blobs.map(|blob| (blob, 0, usize::MAX)), None, act)
}

/// Reads the start of a content: a disk that cannot give it says so when the file is opened. `false` if it does not exist.
pub(crate) fn is_there(blob: &BlobId) -> ExofsResult<bool> {
    match read_at(blob, 0, 1) {
        Err(ExofsError::BlobNotFound) => Ok(false),
        result => result.map(|_| true),
    }
}

/// Content of a blob in one piece, `None` if it does not exist. `NoMemory` for a large file:
/// only for small objects, such as settings. See `read_at`.
pub(crate) fn content(blob: &BlobId) -> ExofsResult<Option<Vec<u8>>> {
    match with_all([blob], || BLOB_CACHE.get(blob)) {
        Err(ExofsError::BlobNotFound) => Ok(None),
        content => content.map(Some),
    }
}

/// Part of a blob; `BlobNotFound` if it does not exist.
pub(crate) fn read_at(blob: &BlobId, offset: usize, count: usize) -> ExofsResult<Vec<u8>> {
    with_pages(&[(blob, offset, count)], None, || BLOB_CACHE.read_at(blob, offset, count))
}

/// Gives `[offset, offset + count)` to `take`, piece by piece and without a copy, until the end of the blob. Returns how much.
/// Calls `pause` now and then: the content may change meanwhile.
pub(crate) fn read_each(blob: &BlobId, offset: usize, count: usize, pause: Pause, take: &mut dyn FnMut(usize, &[u8]) -> bool) -> ExofsResult<usize> {
    let mut done = 0;
    while done < count {
        let at = offset.checked_add(done).ok_or(ExofsError::InvalidArgument)?;
        let part = (blob, at, (count - done).min(BlobPieces::SIZE));
        let pieces = with_pages(&[part], pause, || BLOB_CACHE.pieces(blob, at, count - done))?;
        if pieces.len() == 0 {
            break;
        }
        if !pieces.each(|piece, bytes| take(done + piece, bytes)) {
            return Err(ExofsError::InvalidArgument);
        }
        done += pieces.len();
        pause.inspect(|pause| pause());
    }
    Ok(done)
}

/// The two ends of a write: the pages that it does not fill.
fn ends(blob: &BlobId, offset: usize, count: usize) -> [Part<'_>; 2] {
    [(blob, offset, 1), (blob, offset.saturating_add(count), 1)]
}

/// The last look before a content changes: a former version never does, whoever has let this come so far.
fn check_is_now(blob: &BlobId) -> ExofsResult<()> {
    if store::point_of(blob).is_some() { Err(ExofsError::PermissionDenied) } else { Ok(()) }
}

/// Changes part of a blob, which is created if it does not exist.
pub(crate) fn write_at(blob: BlobId, offset: usize, bytes: &[u8]) -> ExofsResult<usize> {
    check_is_now(&blob)?;
    load_or_create(blob)?;
    with_pages(&ends(&blob, offset, bytes.len()), None, || BLOB_CACHE.write_at(blob, offset, bytes))
}

/// Adds `bytes` at the end of a blob, and returns where they are. The end is read and the bytes are put in one step of
/// the cache: of two programs that add at once, the second one finds the other end.
pub(crate) fn append(blob: BlobId, bytes: &[u8]) -> ExofsResult<usize> {
    check_is_now(&blob)?;
    loop {
        load_or_create(blob)?;
        let start = BLOB_CACHE.len(&blob).unwrap_or(0);
        let add = || with_pages(&ends(&blob, start, bytes.len()), None, || BLOB_CACHE.write_at_if(blob, start, bytes, |len| len == start));
        if with_room(blob, start, bytes.len(), add)?.is_some() {
            return Ok(start);
        }
    }
}

/// Changes the size of a blob, which is created if it does not exist.
pub(crate) fn resize(blob: BlobId, size: usize) -> ExofsResult<()> {
    check_is_now(&blob)?;
    load_or_create(blob)?;
    with_pages(&[(&blob, size, 1)], None, || BLOB_CACHE.resize(blob, size))
}

/// True if there is room for `size` more bytes at `offset` in this blob, beside all that is not saved yet, without saving
/// anything first. A program then knows that its file does not fit while it writes it, not once it has ended. Never waits for
/// the disk once [`store::is_ready`].
pub(crate) fn has_much_room(blob: &BlobId, offset: usize, size: usize) -> bool {
    let store = match store::mounted() {
        Ok(Some(store)) if !blob.is_volatile() => store,
        mounted => return mounted.is_ok(),
    };
    let (room, unsaved) = (store.room(), BLOB_CACHE.unsaved());
    let blocks = |size: usize| size.div_ceil(BLOCK) as u64;
    if blocks(size) < room.for_files(unsaved) {
        return true;
    }
    // On a full disk, what a file has already can still be written again: a save gives the former blocks back.
    let is_there = store.content(blob).is_some_and(|(len, _)| blocks(offset.saturating_add(size)) <= blocks(len as usize));
    is_there && blocks(size) + 2 + unsaved.blocks <= room.free
}

/// A size larger than the disk is refused, even if most of it would be zeros, that take no room.
fn check_size(blob: BlobId, size: usize) -> ExofsResult<()> {
    let most = store::mounted()?.filter(|_| !blob.is_volatile()).map_or(BLOB_CACHE.max_bytes(), |store| store.room().total * BLOCK as u64);
    if size as u64 <= most { Ok(()) } else { Err(ExofsError::NoSpace) }
}

/// Runs `change`, that writes `size` bytes in a blob, if there is room for it.
fn with_room<T>(blob: BlobId, offset: usize, size: usize, mut change: impl FnMut() -> ExofsResult<T>) -> ExofsResult<T> {
    check_size(blob, offset.saturating_add(size))?;
    let mut attempt = || if has_much_room(&blob, offset, size) { change() } else { Err(ExofsError::NoSpace) };
    match attempt() {
        Err(ExofsError::NoSpace) if !blob.is_volatile() && store::mounted()?.is_some() => {
            // A save gives back the room of what was removed, and what is saved can leave the memory. If it
            // fails, the second attempt fails as well, and says it.
            let _ = save_and_wait();
            attempt()
        }
        result => result,
    }
}

/// [`write_at`], for a program.
pub(crate) fn write(blob: BlobId, offset: usize, bytes: &[u8]) -> ExofsResult<usize> {
    with_room(blob, offset, bytes.len(), || write_at(blob, offset, bytes))
}

/// [`resize`], for a program.
pub(crate) fn set_size(blob: BlobId, size: usize) -> ExofsResult<()> {
    check_size(blob, size)?;
    resize(blob, size)
}

/// Makes a content known to the cache, empty if it does not exist.
pub(crate) fn load_or_create(blob: BlobId) -> ExofsResult<()> {
    let store = store::mounted()?;
    loop {
        if load_into_cache(&blob)? {
            return Ok(());
        }
        let is_missing = || store.as_ref().is_none_or(|store| !store.has(&blob));
        if BLOB_CACHE.insert_if_absent(blob, Vec::new(), false, is_missing)? {
            return Ok(());
        }
    }
}
