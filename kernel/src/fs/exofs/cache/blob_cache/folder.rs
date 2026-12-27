//! The names of a folder in use: where each one is in its list, and the list changed in place.
//!
//! A folder with a hundred thousand names costs no more than one with ten: a name is found with one or two looks at the
//! list, a new one is added at the end, and one that goes is only marked. When half of the list is of names that are gone,
//! it is written again without them. What a save writes has none (`BlobSnapshot::close_up`).

use alloc::vec::Vec;

use super::cache::{BlobCache, BlobCacheInner};
use super::entry::{contiguous_buffer, next_content_version, BlobEntry, Page, BLOB_PAGE_SIZE};
use super::snapshot::BlobPageWriter;
use crate::fs::exofs::core::{BlobId, ExofsError, ExofsResult, ObjectId};
use crate::fs::exofs::path::path_index::{check_name, count_in, hash_of, Entry, COUNT_AT, ENTRY, HEADER, KIND_AT, NAME_MAX, OBJECT_AT, REMOVED};

/// Where a name is. No name is at 0: this is a free place.
#[derive(Clone, Copy, Default)]
struct Slot {
    hash: u64,
    at: u32,
}

/// A place whose name is gone: the search goes on past it.
const LEFT: u32 = u32::MAX;

pub(super) struct FolderIndex {
    /// Open addressing, a power of two.
    slots: Vec<Slot>,
    names: usize,
    /// Places that are not free: names, and those that have left.
    taken: usize,
    /// Bytes of the list that belong to names that are gone.
    unused: usize,
    /// All the names by their hash, for listings. Names that are gone may still be there.
    order: Vec<Slot>,
    /// Some names are not in `order`.
    is_order_old: bool,
}

/// One change of a list.
pub enum NameChange<'a> {
    /// The name leads to this from now on, whatever it led to before.
    Give(&'a [u8], ObjectId, u8),
    Take(&'a [u8]),
}

/// Copies what is at `at`, that must be inside the content.
fn read(pages: &[Option<Page>], mut at: usize, out: &mut [u8]) {
    let mut done = 0;
    while done < out.len() {
        let from = at % BLOB_PAGE_SIZE;
        let size = (out.len() - done).min(BLOB_PAGE_SIZE - from);
        match pages.get(at / BLOB_PAGE_SIZE) {
            Some(Some(page)) => out[done..done + size].copy_from_slice(&page[from..from + size]),
            _ => out[done..done + size].fill(0),
        }
        (done, at) = (done + size, at + size);
    }
}

fn entry_at(pages: &[Option<Page>], at: usize) -> Entry {
    let mut bytes = [0u8; ENTRY];
    read(pages, at, &mut bytes);
    Entry::read(&bytes)
}

/// Whether the name at `at` is this one.
fn is_named(pages: &[Option<Page>], at: usize, name: &[u8]) -> bool {
    let mut own = [0u8; NAME_MAX];
    let own = &mut own[..name.len()];
    entry_at(pages, at).name_len == name.len() && {
        read(pages, at + ENTRY, own);
        own == name
    }
}

/// Calls `f(place, entry, name)` for each name. An error if the list is damaged.
fn each_name(pages: &[Option<Page>], len: usize, mut f: impl FnMut(usize, &Entry, &[u8]) -> ExofsResult<()>) -> ExofsResult<()> {
    let mut at = HEADER;
    let mut name = [0u8; NAME_MAX];
    while at < len {
        if len - at < ENTRY {
            return Err(ExofsError::CorruptedStructure);
        }
        let entry = entry_at(pages, at);
        if len - at < entry.size() || entry.name_len > NAME_MAX {
            return Err(ExofsError::CorruptedStructure);
        }
        if entry.kind != REMOVED {
            let name = &mut name[..entry.name_len];
            read(pages, at + ENTRY, name);
            f(at, &entry, name)?;
        }
        at += entry.size();
    }
    Ok(())
}

impl FolderIndex {
    /// `InvalidMagic` if this is not a list of names.
    fn build(pages: &[Option<Page>], len: usize) -> ExofsResult<Self> {
        let mut header = [0u8; HEADER];
        if len < HEADER {
            return Err(ExofsError::InvalidMagic);
        }
        read(pages, 0, &mut header);
        let count = count_in(&header).ok_or(ExofsError::InvalidMagic)? as usize;
        if len > LEFT as usize || count > (len - HEADER) / ENTRY {
            return Err(ExofsError::CorruptedStructure);
        }
        let mut index = Self { slots: Self::room_for(count)?, names: 0, taken: 0, unused: len - HEADER, order: Vec::new(), is_order_old: true };
        each_name(pages, len, |at, entry, name| {
            index.unused -= entry.size();
            if index.names == count || index.find(pages, name).is_some() {
                return Err(ExofsError::CorruptedStructure);
            }
            index.put(hash_of(name), at);
            Ok(())
        })?;
        if index.names == count { Ok(index) } else { Err(ExofsError::CorruptedStructure) }
    }

    /// Free places for so many names, and as many again.
    fn room_for(names: usize) -> ExofsResult<Vec<Slot>> {
        let size = (names.max(6) * 2).next_power_of_two();
        let mut slots = contiguous_buffer(size)?;
        slots.resize(size, Slot::default());
        Ok(slots)
    }

    /// The place in `slots` of a name.
    fn find(&self, pages: &[Option<Page>], name: &[u8]) -> Option<usize> {
        let hash = hash_of(name);
        let mask = self.slots.len() - 1;
        let mut place = hash as usize & mask;
        loop {
            let slot = self.slots[place];
            match slot.at {
                0 => return None,
                LEFT => {}
                at if slot.hash == hash && is_named(pages, at as usize, name) => return Some(place),
                _ => {}
            }
            place = (place + 1) & mask;
        }
    }

    /// Adds a name that is not there. There is a free place.
    fn put(&mut self, hash: u64, at: usize) {
        let mask = self.slots.len() - 1;
        let mut place = hash as usize & mask;
        while !matches!(self.slots[place].at, 0 | LEFT) {
            place = (place + 1) & mask;
        }
        self.taken += usize::from(self.slots[place].at == 0);
        self.slots[place] = Slot { hash, at: at as u32 };
        self.names += 1;
        self.is_order_old = true;
    }

    /// Makes sure that `more` names can come.
    fn make_room(&mut self, more: usize) -> ExofsResult<()> {
        // A quarter of the places stays free, or a search would be long.
        if (self.taken + more) * 4 <= self.slots.len() * 3 {
            return Ok(());
        }
        let old = core::mem::replace(&mut self.slots, Self::room_for(self.names + more)?);
        (self.names, self.taken) = (0, 0);
        old.iter().filter(|slot| !matches!(slot.at, 0 | LEFT)).for_each(|slot| self.put(slot.hash, slot.at as usize));
        Ok(())
    }

    /// The names by their hash. A name that cannot be told refuses the whole list: it is damaged.
    fn sort(&mut self, pages: &[Option<Page>]) -> ExofsResult<()> {
        let mut order = contiguous_buffer::<Slot>(self.names)?;
        for slot in self.slots.iter().filter(|slot| !matches!(slot.at, 0 | LEFT)) {
            let mut name = [0u8; NAME_MAX];
            let name = &mut name[..entry_at(pages, slot.at as usize).name_len];
            read(pages, slot.at as usize + ENTRY, name);
            check_name(name).map_err(|_| ExofsError::CorruptedStructure)?;
            order.push(*slot);
        }
        order.sort_unstable_by_key(|slot| slot.hash);
        self.order = order;
        self.is_order_old = false;
        Ok(())
    }
}

/// The same list without what the names that are gone have left.
pub(super) fn without_the_gone(pages: &[Option<Page>], len: usize) -> ExofsResult<(Vec<Option<Page>>, usize)> {
    let mut out = BlobPageWriter::new(len)?;
    let mut bytes = [0u8; HEADER];
    read(pages, 0, &mut bytes);
    out.push(&bytes)?;
    each_name(pages, len, |at, _, name| {
        let mut entry = [0u8; ENTRY];
        read(pages, at, &mut entry);
        out.push(&entry)?;
        out.push(name)
    })?;
    out.into_pages()
}

impl BlobEntry {
    /// The index, made the first time.
    fn folder(&mut self) -> ExofsResult<&mut FolderIndex> {
        if self.folder.is_none() {
            let index = FolderIndex::build(&self.pages, self.len)?;
            self.folder = Some(alloc::boxed::Box::try_new(index).map_err(|_| ExofsError::NoMemory)?);
        }
        self.folder.as_deref_mut().ok_or(ExofsError::InternalError)
    }

    /// Bytes of a list that a save must not write.
    pub(super) fn has_gone_names(&self) -> bool {
        self.folder.as_ref().is_some_and(|folder| folder.unused != 0)
    }

    /// Writes in pages that belong to this entry alone: see [`BlobEntry::own`].
    fn put(&mut self, mut at: usize, mut bytes: &[u8]) -> ExofsResult<()> {
        while !bytes.is_empty() {
            let from = at % BLOB_PAGE_SIZE;
            let (now, later) = bytes.split_at(bytes.len().min(BLOB_PAGE_SIZE - from));
            Self::page_to_change(&mut self.pages[at / BLOB_PAGE_SIZE])?[from..from + now.len()].copy_from_slice(now);
            (at, bytes) = (at + now.len(), later);
        }
        Ok(())
    }

    /// Makes the pages of `[at, at + size)` ready to be written: after this, [`Self::put`] there does not fail.
    fn own(&mut self, at: usize, size: usize) -> ExofsResult<()> {
        let last = (at + size - 1) / BLOB_PAGE_SIZE;
        self.ensure_page(last)?;
        self.pages[at / BLOB_PAGE_SIZE..=last].iter_mut().try_for_each(|page| Self::page_to_change(page).map(drop))
    }

    /// All of `changes`, whose names are not the same, or none of them.
    fn change_names(&mut self, changes: &[NameChange]) -> ExofsResult<()> {
        const MOST: usize = 2;
        let mut places = [None; MOST];
        let places = places.get_mut(..changes.len()).ok_or(ExofsError::InvalidArgument)?;
        let mut added = 0;
        self.folder()?.make_room(changes.len())?;
        self.own(0, HEADER)?;
        let end = self.len;
        for (change, place) in changes.iter().zip(places.iter_mut()) {
            let (NameChange::Give(name, ..) | NameChange::Take(name)) = change;
            *place = self.folder.as_ref().and_then(|folder| folder.find(&self.pages, name));
            match (*place).and_then(|place| self.folder.as_ref().map(|folder| folder.slots[place].at as usize)) {
                Some(at) => self.own(at, ENTRY)?,
                None if matches!(change, NameChange::Take(_)) => return Err(ExofsError::ObjectNotFound),
                None => {
                    check_name(name)?;
                    added += ENTRY + name.len();
                }
            }
        }
        if added != 0 {
            if end + added >= LEFT as usize {
                return Err(ExofsError::NoSpace);
            }
            self.own(end, added)?;
        }
        // Nothing fails from here on.
        let mut folder = self.folder.take().ok_or(ExofsError::InternalError)?;
        let mut end = end;
        for (change, place) in changes.iter().zip(places) {
            match (change, *place) {
                (NameChange::Take(_), Some(place)) => {
                    let at = core::mem::replace(&mut folder.slots[place].at, LEFT) as usize;
                    folder.names -= 1;
                    folder.unused += entry_at(&self.pages, at).size();
                    self.put(at + KIND_AT, &[REMOVED])?;
                }
                (NameChange::Give(_, object, kind), Some(place)) => {
                    let at = folder.slots[place].at as usize;
                    self.put(at + OBJECT_AT, &object.0)?;
                    self.put(at + KIND_AT, &[*kind])?;
                }
                (NameChange::Give(name, object, kind), None) => {
                    self.put(end, &Entry::bytes(name, object, *kind))?;
                    self.put(end + ENTRY, name)?;
                    folder.put(hash_of(name), end);
                    end += ENTRY + name.len();
                }
                (NameChange::Take(_), None) => {}
            }
        }
        self.put(COUNT_AT, &(folder.names as u32).to_le_bytes())?;
        self.len = end;
        self.dirty = true;
        self.snapshot = None;
        self.version = next_content_version();
        let is_mostly_gone = folder.unused > BLOB_PAGE_SIZE && folder.unused > self.len / 2;
        self.folder = Some(folder);
        if is_mostly_gone {
            // Without memory for that, the next change tries again.
            if let Ok((pages, len)) = without_the_gone(&self.pages, self.len) {
                (self.pages, self.len, self.folder) = (pages, len, None);
            }
        }
        Ok(())
    }
}

impl BlobCache {
    /// What a name leads to in a folder. `BlobNotFound` if the list is not here, `InvalidMagic` if this is not one.
    pub fn find_name(&self, folder: &BlobId, name: &[u8]) -> ExofsResult<Option<(ObjectId, u8)>> {
        self.with_entry(folder, |entry| {
            entry.folder()?;
            let index = entry.folder.as_ref().ok_or(ExofsError::InternalError)?;
            Ok(index.find(&entry.pages, name).map(|place| {
                let found = entry_at(&entry.pages, index.slots[place].at as usize);
                (found.object, found.kind)
            }))
        })
    }

    /// How many names a folder has. Errors as in [`Self::find_name`].
    pub fn count_names(&self, folder: &BlobId) -> ExofsResult<usize> {
        self.with_entry(folder, |entry| entry.folder().map(|index| index.names))
    }

    /// Changes one or two names of a folder in a single step, or nothing. Taking a name that is not there is an error.
    pub fn change_names(&self, folder: BlobId, changes: &[NameChange]) -> ExofsResult<()> {
        let most = changes.iter().map(|change| if let NameChange::Give(name, ..) = change { ENTRY + name.len() } else { 0 }).sum::<usize>();
        let max = self.max_bytes();
        let mut inner = self.inner.lock();
        if !inner.map.contains_key(&folder) {
            return Err(ExofsError::BlobNotFound);
        }
        inner.evict_to_fit_except(most as u64, max, Some(folder))?;
        let entry = inner.map.get_mut(&folder).ok_or(ExofsError::BlobNotFound)?;
        let before = entry.len();
        let changed = entry.change_names(changes);
        entry.touch(crate::arch::time::read_ticks());
        let after = entry.len();
        Self::has_new_size(&mut inner, folder, before, after)?;
        changed
    }

    /// Calls `take(next, name, object, kind)` for the names of a folder from the place `from` (0: all of them), until it
    /// says no. `next` is where to go on after this name, [`Self::PLACES`] at most: it stays right whatever comes and goes.
    pub fn list_names(&self, folder: &BlobId, from: u64, mut take: impl FnMut(u64, &[u8], ObjectId, u8) -> bool) -> ExofsResult<()> {
        self.with_entry(folder, |entry| {
            entry.folder()?;
            let index = entry.folder.as_deref_mut().ok_or(ExofsError::InternalError)?;
            // Who is in the middle of a list does not have to be told what has come since.
            if index.is_order_old && (from == 0 || index.order.is_empty()) {
                index.sort(&entry.pages)?;
            }
            let place = |slot: &Slot| slot.hash / (u64::MAX / Self::PLACES + 1);
            let first = index.order.partition_point(|slot| place(slot) < from);
            for slot in &index.order[first..] {
                let found = entry_at(&entry.pages, slot.at as usize);
                if found.kind == REMOVED {
                    continue;
                }
                let mut name = [0u8; NAME_MAX];
                let name = &mut name[..found.name_len];
                read(&entry.pages, slot.at as usize + ENTRY, name);
                if !take(place(slot) + 1, name, found.object, found.kind) {
                    break;
                }
            }
            Ok(())
        })
    }

    /// How many places there are for the names of a list.
    pub const PLACES: u64 = 1 << 62;

    fn with_entry<T>(&self, id: &BlobId, act: impl FnOnce(&mut BlobEntry) -> ExofsResult<T>) -> ExofsResult<T> {
        let mut inner = self.inner.lock();
        let BlobCacheInner { map, eviction, .. } = &mut *inner;
        let entry = map.get_mut(id).ok_or(ExofsError::BlobNotFound)?;
        entry.touch(crate::arch::time::read_ticks());
        eviction.touch(id);
        act(entry)
    }
}
