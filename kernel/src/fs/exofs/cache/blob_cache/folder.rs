//! The names of a folder in use: where each one is in its list, and the list changed in place.
//!
//! A folder with a hundred thousand names costs no more than one with ten: a name is found with one or two looks at the
//! list, a new one is added at the end, and one that goes is only marked: a save writes the pages that have changed, not the
//! whole list. When half of the list is of names that are gone, it is made again without them.

use alloc::vec::Vec;

use super::cache::BlobCache;
use super::entry::{blocks_of, contiguous_buffer, pieces, BlobEntry};
use crate::fs::exofs::core::{BlobId, ExofsError, ExofsResult, ObjectId};
use crate::fs::exofs::store::{Page, BLOCK};
use crate::fs::exofs::syscall::attributes;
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

impl NameChange<'_> {
    /// In one folder and one step.
    const MOST: usize = 2;
}

/// How many names each content wins or loses in one step.
#[derive(Default)]
struct Counts([(BlobId, i32); 4 * NameChange::MOST]);

impl Counts {
    fn add(&mut self, object: ObjectId, names: i32) {
        let blob = BlobId(object.0);
        // Two folders, and two contents for each change: there is always a place.
        if let Some(place) = self.0.iter_mut().find(|(known, count)| *known == blob || *count == 0) {
            *place = (blob, if place.0 == blob { place.1 + names } else { names });
        }
    }

    fn tell(&self) {
        for &(blob, names) in &self.0 {
            (0..names).for_each(|_| attributes::name_given(blob));
            (names..0).for_each(|_| attributes::name_taken(blob));
        }
    }
}

/// Copies what is at `at`, that must be inside the content. All its pages are here.
fn read(list: &BlobEntry, at: usize, out: &mut [u8]) {
    let mut done = 0;
    for (index, from, size) in pieces(at, out.len()) {
        match list.page_here(index) {
            Some(page) => out[done..done + size].copy_from_slice(&page[from..from + size]),
            None => out[done..done + size].fill(0),
        }
        done += size;
    }
}

fn entry_at(list: &BlobEntry, at: usize) -> Entry {
    let mut bytes = [0u8; ENTRY];
    read(list, at, &mut bytes);
    Entry::read(&bytes)
}

/// Whether the name at `at` is this one.
fn is_named(list: &BlobEntry, at: usize, name: &[u8]) -> bool {
    let mut own = [0u8; NAME_MAX];
    let own = &mut own[..name.len()];
    entry_at(list, at).name_len == name.len() && {
        read(list, at + ENTRY, own);
        own == name
    }
}

/// Calls `f(place, entry, name)` for each name. An error if the list is damaged.
fn each_name(list: &BlobEntry, mut f: impl FnMut(usize, &Entry, &[u8]) -> ExofsResult<()>) -> ExofsResult<()> {
    let (mut at, len) = (HEADER, list.len);
    let mut name = [0u8; NAME_MAX];
    while at < len {
        if len - at < ENTRY {
            return Err(ExofsError::CorruptedStructure);
        }
        let entry = entry_at(list, at);
        if len - at < entry.size() || entry.name_len > NAME_MAX {
            return Err(ExofsError::CorruptedStructure);
        }
        if entry.kind != REMOVED {
            let name = &mut name[..entry.name_len];
            read(list, at + ENTRY, name);
            f(at, &entry, name)?;
        }
        at += entry.size();
    }
    Ok(())
}

impl FolderIndex {
    /// `InvalidMagic` if this is not a list of names.
    fn build(list: &BlobEntry) -> ExofsResult<Self> {
        let (mut header, len) = ([0u8; HEADER], list.len);
        if len < HEADER {
            return Err(ExofsError::InvalidMagic);
        }
        read(list, 0, &mut header);
        let count = count_in(&header).ok_or(ExofsError::InvalidMagic)? as usize;
        if len > LEFT as usize || count > (len - HEADER) / ENTRY {
            return Err(ExofsError::CorruptedStructure);
        }
        let mut index = Self { slots: Self::room_for(count)?, names: 0, taken: 0, unused: len - HEADER, order: Vec::new(), is_order_old: true };
        each_name(list, |at, entry, name| {
            index.unused -= entry.size();
            if index.names == count || index.find(list, name).is_some() {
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
    fn find(&self, list: &BlobEntry, name: &[u8]) -> Option<usize> {
        let hash = hash_of(name);
        let mask = self.slots.len() - 1;
        let mut place = hash as usize & mask;
        loop {
            let slot = self.slots[place];
            match slot.at {
                0 => return None,
                LEFT => {}
                at if slot.hash == hash && is_named(list, at as usize, name) => return Some(place),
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
    fn sort(&mut self, list: &BlobEntry) -> ExofsResult<()> {
        let mut order = contiguous_buffer::<Slot>(self.names)?;
        for slot in self.slots.iter().filter(|slot| !matches!(slot.at, 0 | LEFT)) {
            let mut name = [0u8; NAME_MAX];
            let name = &mut name[..entry_at(list, slot.at as usize).name_len];
            read(list, slot.at as usize + ENTRY, name);
            check_name(name).map_err(|_| ExofsError::CorruptedStructure)?;
            order.push(*slot);
        }
        order.sort_unstable_by_key(|slot| slot.hash);
        self.order = order;
        self.is_order_old = false;
        Ok(())
    }
}

/// The pages of the same list without what the names that are gone have left, and its size.
fn without_the_gone(list: &BlobEntry) -> ExofsResult<(Vec<Option<Page>>, usize)> {
    let mut out = contiguous_buffer(blocks_of(list.len) as usize)?;
    let mut page = contiguous_buffer::<u8>(BLOCK)?;
    let mut push = |mut bytes: &[u8], is_end: bool| -> ExofsResult<()> {
        while !bytes.is_empty() || is_end && !page.is_empty() {
            let (now, later) = bytes.split_at(bytes.len().min(BLOCK - page.len()));
            page.extend_from_slice(now);
            bytes = later;
            if page.len() == BLOCK || is_end {
                out.push(Some(Page::with(None, 0, &page)?));
                page.clear();
            }
        }
        Ok(())
    };
    let mut bytes = [0u8; HEADER];
    read(list, 0, &mut bytes);
    push(&bytes, false)?;
    let mut len = HEADER;
    each_name(list, |at, entry, name| {
        let mut bytes = [0u8; ENTRY];
        read(list, at, &mut bytes);
        push(&bytes, false)?;
        len += entry.size();
        push(name, false)
    })?;
    push(&[], true)?;
    Ok((out, len))
}

impl BlobEntry {
    /// Makes the index, the first time. `PagesAbsent` if the list is not all here.
    fn make_index(&mut self) -> ExofsResult<()> {
        if self.folder.is_none() {
            if self.absent(0, blocks_of(self.len)).is_some() {
                return Err(ExofsError::PagesAbsent);
            }
            let index = FolderIndex::build(self)?;
            self.folder = Some(alloc::boxed::Box::try_new(index).map_err(|_| ExofsError::NoMemory)?);
        }
        Ok(())
    }

    /// Calls `act` with the index and the list. The index stays aside meanwhile.
    fn with_index<T>(&mut self, act: impl FnOnce(&mut FolderIndex, &mut Self) -> ExofsResult<T>) -> ExofsResult<T> {
        self.make_index()?;
        let mut index = self.folder.take().ok_or(ExofsError::InternalError)?;
        let result = act(&mut index, self);
        self.folder = Some(index);
        result
    }

    /// Writes in pages that belong to this entry alone.
    fn put(&mut self, at: usize, bytes: &[u8]) -> ExofsResult<()> {
        let mut done = 0;
        for (index, from, size) in pieces(at, bytes.len()) {
            self.page_to_change(index)?[from..from + size].copy_from_slice(&bytes[done..done + size]);
            done += size;
        }
        Ok(())
    }

    /// Makes the pages of `[at, at + size)` ready to be written: after this, [`Self::put`] there does not fail.
    fn own_all(&mut self, at: usize, size: usize) -> ExofsResult<()> {
        pieces(at, size).try_for_each(|(index, ..)| self.own(index))
    }

    /// All of `changes`, whose names are not the same, or none of them.
    fn change_names(&mut self, changes: &[NameChange], counts: &mut Counts) -> ExofsResult<()> {
        self.with_index(|folder, list| folder.change(list, changes, counts))?;
        let is_mostly_gone = self.folder.as_ref().is_some_and(|folder| folder.unused > BLOCK && folder.unused > self.len / 2);
        if is_mostly_gone {
            // Without memory for that, the next change tries again.
            if let Ok((pages, len)) = without_the_gone(self) {
                self.replace(pages, len);
            }
        }
        Ok(())
    }
}

/// Where each name of a change is, if it is there.
type Places = [Option<usize>; NameChange::MOST];

impl FolderIndex {
    /// Makes ready all that `changes` need: once done, and as long as nothing else happens to this folder, they do not fail.
    fn prepare(&mut self, list: &mut BlobEntry, changes: &[NameChange]) -> ExofsResult<Places> {
        let mut all = [None; NameChange::MOST];
        let places = all.get_mut(..changes.len()).ok_or(ExofsError::InvalidArgument)?;
        let mut added = 0;
        self.make_room(changes.len())?;
        list.own_all(0, HEADER)?;
        for (change, place) in changes.iter().zip(places.iter_mut()) {
            let (NameChange::Give(name, ..) | NameChange::Take(name)) = change;
            *place = self.find(list, name);
            match place.map(|place| self.slots[place].at as usize) {
                Some(at) => list.own_all(at, ENTRY)?,
                None if matches!(change, NameChange::Take(_)) => return Err(ExofsError::ObjectNotFound),
                None => {
                    check_name(name)?;
                    added += ENTRY + name.len();
                }
            }
        }
        if list.len + added >= LEFT as usize {
            return Err(ExofsError::NoSpace);
        }
        list.own_all(list.len, added)?;
        Ok(all)
    }

    fn change(&mut self, list: &mut BlobEntry, changes: &[NameChange], counts: &mut Counts) -> ExofsResult<()> {
        let places = self.prepare(list, changes)?;
        let mut end = list.len;
        for (change, place) in changes.iter().zip(places) {
            match (change, place) {
                (NameChange::Take(_), Some(place)) => {
                    let at = core::mem::replace(&mut self.slots[place].at, LEFT) as usize;
                    let gone = entry_at(list, at);
                    counts.add(gone.object, -1);
                    self.names -= 1;
                    self.unused += gone.size();
                    list.put(at + KIND_AT, &[REMOVED])?;
                }
                (NameChange::Give(_, object, kind), Some(place)) => {
                    let at = self.slots[place].at as usize;
                    counts.add(entry_at(list, at).object, -1);
                    counts.add(*object, 1);
                    list.put(at + OBJECT_AT, &object.0)?;
                    list.put(at + KIND_AT, &[*kind])?;
                }
                (NameChange::Give(name, object, kind), None) => {
                    counts.add(*object, 1);
                    list.put(end, &Entry::bytes(name, object, *kind))?;
                    list.put(end + ENTRY, name)?;
                    self.put(hash_of(name), end);
                    end += ENTRY + name.len();
                }
                (NameChange::Take(_), None) => {}
            }
        }
        list.put(COUNT_AT, &(self.names as u32).to_le_bytes())?;
        list.names_have_changed(end);
        Ok(())
    }
}

impl BlobCache {
    /// What a name leads to in a folder. `BlobNotFound` if the list is not here, `InvalidMagic` if this is not one.
    pub fn find_name(&self, folder: &BlobId, name: &[u8]) -> ExofsResult<Option<(ObjectId, u8)>> {
        self.change(folder, |list| {
            list.with_index(|index, list| {
                Ok(index.find(list, name).map(|place| {
                    let found = entry_at(list, index.slots[place].at as usize);
                    (found.object, found.kind)
                }))
            })
        })
    }

    /// How many names a folder has. Errors as in [`Self::find_name`].
    pub fn count_names(&self, folder: &BlobId) -> ExofsResult<usize> {
        self.change(folder, |list| list.with_index(|index, _| Ok(index.names)))
    }

    /// Changes names in one or two folders in a single step, or nothing. Taking a name that is not there is an error.
    /// How many names the contents have changes in this step as well: a save sees all of it, or nothing.
    pub fn change_names(&self, changes: &[(BlobId, &[NameChange])]) -> ExofsResult<()> {
        let mut inner = self.inner.lock();
        inner.make_room(4 * changes.len() as u64, self.max_bytes())?;
        for (folder, changes) in changes {
            inner.change(folder, |list| list.with_index(|index, list| index.prepare(list, changes)))?;
        }
        let mut counts = Counts::default();
        crate::syscall::progress::changing();
        for (folder, changes) in changes {
            inner.change(folder, |list| list.change_names(changes, &mut counts))?;
        }
        counts.tell();
        Ok(())
    }

    /// Calls `take(next, name, object, kind)` for the names of a folder from the place `from` (0: all of them), until it
    /// says no. `next` is where to go on after this name, [`Self::PLACES`] at most: it stays right whatever comes and goes.
    pub fn list_names(&self, folder: &BlobId, from: u64, mut take: impl FnMut(u64, &[u8], ObjectId, u8) -> bool) -> ExofsResult<()> {
        self.change(folder, |list| list.with_index(|index, list| {
            // Who is in the middle of a list does not have to be told what has come since.
            if index.is_order_old && (from == 0 || index.order.is_empty()) {
                index.sort(list)?;
            }
            let place = |slot: &Slot| slot.hash / (u64::MAX / Self::PLACES + 1);
            let first = index.order.partition_point(|slot| place(slot) < from);
            for slot in &index.order[first..] {
                let found = entry_at(list, slot.at as usize);
                if found.kind == REMOVED {
                    continue;
                }
                let mut name = [0u8; NAME_MAX];
                let name = &mut name[..found.name_len];
                read(list, slot.at as usize + ENTRY, name);
                if !take(place(slot) + 1, name, found.object, found.kind) {
                    break;
                }
            }
            Ok(())
        }))
    }

    /// How many places there are for the names of a list.
    pub const PLACES: u64 = 1 << 62;
}
