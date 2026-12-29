//! Whole contents, for those who need them so: programs, lists, the check of the disk.

use alloc::vec::Vec;

use super::checkpoint::reserve;
use super::engine::{blocks_of, has_tables, Store};
use super::format::{Place, BLOCK, TABLE};
use crate::fs::exofs::cache::blob_cache::contiguous_buffer;
use crate::fs::exofs::core::{BlobId, ExofsError, ExofsResult};
use crate::fs::exofs::syscall::attributes::Attributes;

/// Blocks of the disk.
#[derive(Clone, Copy, Debug)]
pub struct Room {
    pub total: u64,
    pub free: u64,
    /// Not for files.
    pub reserve: u64,
    /// How many contents there are.
    pub contents: u64,
}

/// What waits for a save.
#[derive(Clone, Copy, Debug, Default)]
pub struct Unsaved {
    pub contents: u64,
    /// See [`blocks_to_write`].
    pub blocks: u64,
}

impl Room {
    /// Blocks that files can still have, once all that waits is written.
    pub fn for_files(&self, unsaved: Unsaved) -> u64 {
        // The records of new files, in both copies of the checkpoint and of the next one, whose blocks are not all full.
        const FILES: u64 = 2;
        let left = self.free.saturating_sub(self.reserve + unsaved.blocks + unsaved.contents / FILES + 5);
        // One table for each part of a large file.
        left - left.div_ceil(TABLE as u64 + 1)
    }
}

/// Blocks that a save needs for `changed` blocks of a content of this size: its tables are written with them.
pub fn blocks_to_write(size: u64, changed: u64) -> u64 {
    if has_tables(size) { changed + changed.min(blocks_of(size).div_ceil(TABLE as u64)) } else { changed }
}

impl Store {
    pub fn has(&self, blob: &BlobId) -> bool {
        self.content(blob).is_some()
    }

    pub fn room(&self) -> Room {
        let state = self.state.lock();
        let free = match &state.root {
            Some(_) => state.space.free(),
            // Its first save takes what it needs for itself. A disk that is too small has no room at all.
            None => super::load::new_disk(&self.disk).map_or(0, |(_, space)| space.free()),
        };
        Room { total: self.disk.blocks(), free, reserve: reserve(&state, 0), contents: state.contents.len() as u64 }
    }

    /// Every content that the disk has, with its size.
    pub fn contents(&self) -> ExofsResult<Vec<(BlobId, u64)>> {
        let state = self.state.lock();
        let mut out = Vec::new();
        out.try_reserve_exact(state.contents.len()).map_err(|_| ExofsError::NoMemory)?;
        out.extend(state.contents.iter().map(|(blob, content)| (*blob, content.size)));
        Ok(out)
    }

    /// Grows with each save.
    pub fn sequence(&self) -> u64 {
        self.state.lock().sequence
    }

    pub fn has_rights(&self, blob: &BlobId) -> bool {
        self.state.lock().rights.contains_key(blob)
    }

    /// The rights that the disk has, once the machine starts.
    pub fn rights(&self) -> Vec<(BlobId, Attributes)> {
        self.state.lock().rights.iter().map(|(blob, (_, rights))| (*blob, *rights)).collect()
    }

    /// Records that were lost, because neither of their copies was good.
    pub fn damaged(&self) -> u64 {
        self.state.lock().damaged
    }

    /// Gives a content to `take`, some blocks at a time. `Ok(false)` if the disk does not have it. What was given is only good
    /// if there is no error: it may have been saved meanwhile.
    fn each_part(&self, blob: &BlobId, mut take: impl FnMut(u64, &[Option<super::Page>], u64) -> ExofsResult<()>) -> ExofsResult<bool> {
        const AT_ONCE: u64 = 64;
        let Some((size, version)) = self.content(blob) else { return Ok(false) };
        let mut pages = Vec::new();
        for first in (0..blocks_of(size)).step_by(AT_ONCE as usize) {
            pages.clear();
            pages.resize((blocks_of(size) - first).min(AT_ONCE) as usize, None);
            self.read(blob, first, &mut pages)?;
            take(first, &pages, size)?;
        }
        if self.content(blob).is_some_and(|(_, now)| now == version) { Ok(true) } else { Err(ExofsError::CommitInProgress) }
    }

    /// Runs `read` again as long as a save changes what it reads.
    fn stable<T>(&self, mut read: impl FnMut() -> ExofsResult<T>) -> ExofsResult<T> {
        const TURNS: usize = 16;
        for _ in 0..TURNS {
            match read() {
                Err(ExofsError::CommitInProgress) => {}
                result => return result,
            }
        }
        Err(ExofsError::IoError)
    }

    /// A content in one piece, `None` if the disk does not have it. `NoMemory` if it is too large for that.
    pub fn read_all(&self, blob: &BlobId) -> ExofsResult<Option<Vec<u8>>> {
        self.stable(|| {
            let size = self.content(blob).map_or(0, |(size, _)| size as usize);
            let mut out = contiguous_buffer(size.next_multiple_of(BLOCK))?;
            let is_there = self.each_part(blob, |_, pages, _| {
                pages.iter().for_each(|page| match page {
                    Some(page) => out.extend_from_slice(&page[..]),
                    None => out.resize(out.len() + BLOCK, 0),
                });
                Ok(())
            })?;
            out.truncate(size);
            Ok(is_there.then_some(out))
        })
    }

    /// Reads a whole content for its checksums only. `Ok(false)` if the disk does not have it.
    pub fn verify(&self, blob: &BlobId) -> ExofsResult<bool> {
        self.stable(|| self.each_part(blob, |_, _, _| Ok(())))
    }

    /// What can be read of a small content, good or not. For repairs only.
    pub fn read_damaged(&self, blob: &BlobId) -> ExofsResult<Vec<u8>> {
        let Some(content) = self.state.lock().contents.get(blob).cloned() else { return Ok(Vec::new()) };
        let mut out = contiguous_buffer(content.size as usize + BLOCK)?;
        for index in 0..blocks_of(content.size) {
            let place = if has_tables(content.size) {
                let table = content.places[(index / TABLE as u64) as usize];
                // Nobody knows where its blocks are any more.
                self.table(table).map_or(Place::NOWHERE, |table| table[(index % TABLE as u64) as usize])
            } else {
                content.places[index as usize]
            };
            match self.disk.read_one(place.block).ok().filter(|_| place.block != 0) {
                Some(block) => out.extend_from_slice(&block[..]),
                None => out.resize(out.len() + BLOCK, 0),
            }
        }
        out.truncate(content.size as usize);
        Ok(out)
    }

    /// Writes a checkpoint, whatever the log has.
    #[cfg(test)]
    pub fn tidy_now(&self) -> ExofsResult<()> {
        self.checkpoint_with(None).map_err(|(error, _)| error)
    }

    /// The blocks of the two copies of the last checkpoint, for the attacks of the tests.
    #[cfg(test)]
    pub fn list_places(&self) -> [Vec<usize>; 2] {
        let state = self.state.lock();
        state.root.as_ref().unwrap().checkpoint.each_ref().map(|runs| runs.iter().flat_map(|run| run.start as usize..run.end() as usize).collect())
    }

    /// Where the first block of a content is, for the attacks of the tests.
    #[cfg(test)]
    pub fn first_block(&self, blob: &BlobId) -> Option<u64> {
        let content = self.state.lock().contents.get(blob).cloned()?;
        let place = *content.places.first()?;
        if has_tables(content.size) { self.table(place).ok().map(|table| table[0].block) } else { Some(place.block) }
    }

}
