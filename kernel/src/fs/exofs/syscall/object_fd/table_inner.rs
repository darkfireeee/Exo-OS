//! # fs/exofs/syscall/object_fd/table_inner.rs — Open files of all the programs
//!
//! The table grows by pages when it needs to. Each place is in one list: the free ones, or those of its file. Opening,
//! closing and asking who else has a file open never go through the whole table, nor through all those who have this file.

use crate::memory::utils::map::Map;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};

use super::entry::{ObjectFdEntry, FD_RESERVED, MAX_FDS};
use super::flags as open_flags;
use crate::fs::exofs::core::types::BlobId;
use crate::fs::exofs::core::{ExofsError, ExofsResult};
use crate::fs::exofs::posix_bridge::fcntl_lock::{lock_object, FLOCK_TABLE};
use crate::security::shares::{Asker, Charge, Kind};

static NEXT_DESCRIPTION: AtomicU64 = AtomicU64::new(1);

const PER_PAGE: usize = 32;
const PAGES: usize = MAX_FDS / PER_PAGE;
/// Lists of the files that are open, by a hash of their number.
const LISTS: usize = 1024;
/// The list of the free places.
const FREE: usize = LISTS;
const NONE: u32 = u32::MAX;

struct Place {
    entry: ObjectFdEntry,
    /// What it costs to the user who has opened it, as long as it is open.
    charge: Option<Charge>,
    next: u32,
    previous: u32,
}

/// How many descriptors lead to a file.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Users {
    pub all: u32,
    pub readers: u32,
    pub writers: u32,
}

impl Users {
    fn of(entry: &ObjectFdEntry) -> Self {
        Self { all: 1, readers: entry.can_read().into(), writers: entry.can_write().into() }
    }
}

const _: () = assert!(size_of::<Place>() * PER_PAGE <= 4096, "a page of the heap");
const _: () = assert!(MAX_FDS == Kind::OpenFiles.size());

pub struct ObjectFdTableInner {
    pages: [Vec<Place>; PAGES],
    page_count: usize,
    /// The first place of each list.
    first: [u32; LISTS + 1],
    open_count: u32,
    /// Each file that is open. One that thousands of descriptors lead to is asked about each time that one of them closes.
    users: Map<BlobId, Users>,
}

fn list_of(blob: &BlobId) -> usize {
    blob.spread() as usize % LISTS
}

fn index_of(fd: u32) -> Option<usize> {
    fd.checked_sub(FD_RESERVED).map(|index| index as usize)
}

impl ObjectFdTableInner {
    pub const fn new() -> Self {
        Self { pages: [const { Vec::new() }; PAGES], page_count: 0, first: [NONE; LISTS + 1], open_count: 0, users: Map::new() }
    }

    fn place(&self, index: usize) -> &Place {
        &self.pages[index / PER_PAGE][index % PER_PAGE]
    }

    fn place_mut(&mut self, index: usize) -> &mut Place {
        &mut self.pages[index / PER_PAGE][index % PER_PAGE]
    }

    pub fn entry_mut(&mut self, index: usize) -> &mut ObjectFdEntry {
        &mut self.place_mut(index).entry
    }

    fn put_in(&mut self, list: usize, index: usize) {
        let first = core::mem::replace(&mut self.first[list], index as u32);
        (self.place_mut(index).next, self.place_mut(index).previous) = (first, NONE);
        if first != NONE {
            self.place_mut(first as usize).previous = index as u32;
        }
    }

    fn take_from(&mut self, list: usize, index: usize) {
        let (next, previous) = (self.place(index).next, self.place(index).previous);
        // One that is damaged would tie two lists together, and whoever goes through them would never come to an end. The table is put
        // in order after this.
        let before = if previous == NONE { self.first[list] } else { self.place(previous as usize).next };
        assert!(before == index as u32 && (next == NONE || self.place(next as usize).previous == index as u32), "a list of open files is damaged");
        match previous {
            NONE => self.first[list] = next,
            previous => self.place_mut(previous as usize).next = next,
        }
        if next != NONE {
            self.place_mut(next as usize).previous = previous;
        }
    }

    /// One more page of free places, the lowest ones first.
    fn grow(&mut self) -> ExofsResult<()> {
        let page = self.pages.get_mut(self.page_count).ok_or(ExofsError::NoSpace)?;
        page.try_reserve_exact(PER_PAGE).map_err(|_| ExofsError::NoMemory)?;
        page.resize_with(PER_PAGE, || Place { entry: ObjectFdEntry::empty(), charge: None, next: NONE, previous: NONE });
        let start = self.page_count * PER_PAGE;
        self.page_count += 1;
        (start..start + PER_PAGE).rev().for_each(|index| self.put_in(FREE, index));
        Ok(())
    }

    fn free_place(&mut self) -> ExofsResult<usize> {
        if self.first[FREE] == NONE {
            self.grow()?;
        }
        Ok(self.first[FREE] as usize)
    }

    fn charge(&self, asker: Asker) -> ExofsResult<Charge> {
        asker.place(Kind::OpenFiles, self.open_count as usize).ok_or(ExofsError::NoSpace)
    }

    fn fill(&mut self, index: usize, entry: ObjectFdEntry, charge: Charge) {
        self.take_from(FREE, index);
        (self.place_mut(index).entry, self.place_mut(index).charge) = (entry, Some(charge));
        self.put_in(list_of(&entry.blob_id), index);
        self.count(&entry);
    }

    fn count(&mut self, entry: &ObjectFdEntry) {
        self.open_count += 1;
        let (users, more) = (self.users.get_or_default(entry.blob_id), Users::of(entry));
        *users = Users { all: users.all + more.all, readers: users.readers + more.readers, writers: users.writers + more.writers };
    }

    fn empty(&mut self, index: usize) {
        let gone = self.place(index).entry;
        self.take_from(list_of(&gone.blob_id), index);
        let less = Users::of(&gone);
        if let Some(users) = self.users.get_mut(&gone.blob_id) {
            *users = Users { all: users.all.saturating_sub(less.all), readers: users.readers.saturating_sub(less.readers), writers: users.writers.saturating_sub(less.writers) };
            if users.all == 0 {
                self.users.remove(&gone.blob_id);
            }
        }
        (self.place_mut(index).entry, self.place_mut(index).charge) = (ObjectFdEntry::empty(), None);
        self.put_in(FREE, index);
        self.open_count -= 1;
    }

    /// After a fault of the kernel in the middle of a change: the places say what is open, and all the rest is made again from them.
    pub fn put_in_order(&mut self) {
        // Its nodes may lead anywhere.
        core::mem::forget(core::mem::take(&mut self.users));
        self.page_count = self.pages.iter().take_while(|page| page.len() == PER_PAGE).count();
        (self.first, self.open_count) = ([NONE; LISTS + 1], 0);
        let count = self.page_count * PER_PAGE;
        for index in (0..count).rev() {
            let place = self.place_mut(index);
            // One that was being opened, or closed: nobody has its number.
            if place.entry.is_free() || place.charge.is_none() {
                (place.entry, place.charge) = (ObjectFdEntry::empty(), None);
                self.put_in(FREE, index);
                continue;
            }
            let entry = place.entry;
            self.put_in(list_of(&entry.blob_id), index);
            self.count(&entry);
        }
        // How many share each opened file. One whose first descriptor has gone, and not said who comes after it, starts again
        // from what it knew.
        for index in 0..count {
            let entry = self.place(index).entry;
            if entry.is_free() {
                continue;
            }
            let shared = self.slot_of_fd(entry.shared_fd).filter(|&at| self.place(at).entry.is_canonical() && self.place(at).entry.blob_id == entry.blob_id);
            match shared {
                Some(at) if at == index => {
                    let users = self.places_of(&entry.blob_id).filter(|&other| self.place(other).entry.shared_fd == entry.fd).count();
                    self.entry_mut(at).ref_count = users as u32;
                }
                Some(_) => {}
                None => {
                    let former = entry.shared_fd;
                    let others: Vec<usize> = self.places_of(&entry.blob_id).filter(|&other| self.place(other).entry.shared_fd == former).collect();
                    others.iter().for_each(|&other| self.entry_mut(other).shared_fd = entry.fd);
                    self.entry_mut(index).ref_count = others.len() as u32;
                }
            }
        }
    }

    /// The descriptors that lead to a file, by their place.
    fn places_of<'a>(&'a self, blob: &'a BlobId) -> impl Iterator<Item = usize> + 'a {
        let some = |index: u32| (index != NONE).then_some(index as usize);
        core::iter::successors(some(self.first[list_of(blob)]), move |&index| some(self.place(index).next)).filter(move |&index| self.place(index).entry.blob_id == *blob)
    }

    pub fn users_of(&self, blob: &BlobId) -> Users {
        self.users.get(blob).copied().unwrap_or_default()
    }

    /// The descriptors that lead to a file.
    #[cfg(test)]
    pub fn of<'a>(&'a self, blob: &'a BlobId) -> impl Iterator<Item = &'a ObjectFdEntry> + 'a {
        self.places_of(blob).map(|index| &self.place(index).entry)
    }

    pub fn all(&self) -> impl Iterator<Item = &ObjectFdEntry> {
        self.pages[..self.page_count].iter().flatten().map(|place| &place.entry).filter(|entry| !entry.is_free())
    }

    #[cfg(test)]
    pub fn reset(&mut self) {
        *self = Self::new();
    }

    fn slot_of_fd(&self, fd: u32) -> Option<usize> {
        let index = index_of(fd).filter(|&index| index < self.page_count * PER_PAGE)?;
        (!self.place(index).entry.is_free()).then_some(index)
    }

    /// The place that keeps the cursor and the flags of the opened file, that `dup` and `fork` share.
    pub fn canonical_slot_of_fd(&self, fd: u32) -> ExofsResult<usize> {
        let index = self.slot_of_fd(fd).ok_or(ExofsError::ObjectNotFound)?;
        let entry = &self.place(index).entry;
        if entry.is_canonical() { Ok(index) } else { self.slot_of_fd(entry.shared_fd).ok_or(ExofsError::ObjectNotFound) }
    }

    /// Opens a new fd->BlobId mapping.
    pub fn open_slot(&mut self, blob_id: BlobId, flags: u32, size: u64, owner_uid: u64, asker: Asker) -> ExofsResult<u32> {
        let charge = self.charge(asker)?;
        let index = self.free_place()?;
        let fd = FD_RESERVED + index as u32;
        let entry = ObjectFdEntry {
            fd,
            shared_fd: fd,
            blob_id,
            flags,
            cursor: 0,
            size,
            ref_count: 1,
            owner_uid,
            was: None,
            is_folder: false,
            description: NEXT_DESCRIPTION.fetch_add(1, Ordering::Relaxed),
            is_flocked: false,
        };
        self.fill(index, entry, charge);
        Ok(fd)
    }

    /// Closes an fd (returns true if found and closed).
    pub fn close_slot(&mut self, fd: u32) -> bool {
        let Some(index) = self.slot_of_fd(fd) else { return false };
        let gone = self.place(index).entry;
        if !gone.is_canonical() {
            self.empty(index);
            if let Some(shared) = self.slot_of_fd(gone.shared_fd) {
                let entry = self.entry_mut(shared);
                entry.ref_count = entry.ref_count.saturating_sub(1);
            }
            return true;
        }
        // Another descriptor of the same opened file keeps its cursor and its flags from now on. Said before this one goes: a fault
        // of the kernel may come between the two.
        let others: Option<usize> = self.places_of(&gone.blob_id).find(|&other| other != index && self.place(other).entry.shared_fd == fd);
        let Some(heir) = others.filter(|_| gone.ref_count > 1) else {
            self.empty(index);
            return true;
        };
        let ObjectFdEntry { fd: new_fd, owner_uid, .. } = self.place(heir).entry;
        *self.entry_mut(heir) = ObjectFdEntry { fd: new_fd, shared_fd: new_fd, ref_count: gone.ref_count - 1, owner_uid, ..gone };
        let mut next = self.first[list_of(&gone.blob_id)];
        while next != NONE {
            let place = self.place_mut(next as usize);
            if place.entry.shared_fd == fd {
                place.entry.shared_fd = new_fd;
            }
            next = place.next;
        }
        self.empty(index);
        true
    }

    /// Reads an fd entry (cloned).
    pub fn get_entry(&self, fd: u32) -> ExofsResult<ObjectFdEntry> {
        let index = self.slot_of_fd(fd).ok_or(ExofsError::ObjectNotFound)?;
        let mut entry = self.place(self.canonical_slot_of_fd(fd)?).entry;
        (entry.fd, entry.owner_uid) = (fd, self.place(index).entry.owner_uid);
        Ok(entry)
    }

    /// Changes what all the descriptors of an opened file share.
    pub fn change(&mut self, fd: u32, change: impl FnOnce(&mut ObjectFdEntry)) -> ExofsResult<()> {
        let index = self.canonical_slot_of_fd(fd)?;
        change(self.entry_mut(index));
        Ok(())
    }

    /// Closes `fd`. The locks of `flock` go with the last descriptor of their open file.
    pub fn close_and_unlock(&mut self, fd: u32) -> bool {
        let entry = self.get_entry(fd);
        if !self.close_slot(fd) {
            return false;
        }
        if let Ok(gone) = entry {
            // It was the only descriptor of its open file.
            if gone.is_flocked && gone.ref_count <= 1 {
                FLOCK_TABLE.release_holder(lock_object(&gone.blob_id), gone.description);
            }
        }
        true
    }

    /// Updates the status flags of a canonical fd.
    pub fn set_status_flags(&mut self, fd: u32, flags: u32) -> ExofsResult<u32> {
        const MUTABLE: u32 = open_flags::O_APPEND | open_flags::O_NONBLOCK;
        let index = self.canonical_slot_of_fd(fd)?;
        let entry = self.entry_mut(index);
        entry.flags = entry.flags & !MUTABLE | flags & MUTABLE;
        Ok(entry.flags)
    }

    /// Another descriptor of the same opened file, for `owner_uid`.
    pub fn dup_fd_with_owner(&mut self, fd: u32, owner_uid: u64, asker: Asker) -> ExofsResult<u32> {
        let shared = self.canonical_slot_of_fd(fd)?;
        let charge = self.charge(asker)?;
        let index = self.free_place()?;
        let new_fd = FD_RESERVED + index as u32;
        self.add_descriptor(shared, index, owner_uid, charge);
        Ok(new_fd)
    }

    fn add_descriptor(&mut self, shared: usize, index: usize, owner_uid: u64, charge: Charge) {
        let entry = self.entry_mut(shared);
        entry.ref_count = entry.ref_count.saturating_add(1);
        let entry = ObjectFdEntry { fd: FD_RESERVED + index as u32, ref_count: 0, owner_uid, ..*entry };
        self.fill(index, entry, charge);
    }

    #[cfg(test)]
    pub fn open_count(&self) -> u32 {
        self.open_count
    }

    /// Checks the lists against the places themselves.
    #[cfg(test)]
    pub fn is_sound(&self) -> bool {
        let count = self.page_count * PER_PAGE;
        let mut seen = alloc::vec![0u8; count];
        for (list, &first) in self.first.iter().enumerate() {
            let (mut index, mut previous) = (first, NONE);
            while index != NONE {
                let place = self.place(index as usize);
                let is_right = if place.entry.is_free() { list == FREE } else { list_of(&place.entry.blob_id) == list && place.entry.fd == FD_RESERVED + index };
                if !is_right || place.previous != previous || place.entry.is_free() != place.charge.is_none() {
                    return false;
                }
                seen[index as usize] += 1;
                (previous, index) = (index, place.next);
            }
        }
        let mut users: Map<BlobId, Users> = Map::new();
        for entry in self.all() {
            let of_this = users.get_or_default(entry.blob_id);
            of_this.all += 1;
            of_this.readers += u32::from(entry.can_read());
            of_this.writers += u32::from(entry.can_write());
        }
        if users != self.users {
            return false;
        }
        let shares = |entry: &ObjectFdEntry| self.all().filter(|other| other.shared_fd == entry.fd).count() as u32;
        seen.iter().all(|&times| times == 1) && self.all().count() == self.open_count as usize && self.all().all(|entry| !entry.is_canonical() || entry.ref_count == shares(entry))
    }

    /// What a fault of the kernel may leave: the lists and the counts say anything, and one descriptor, in the hands of whoever was
    /// stopped, is half made.
    #[cfg(test)]
    pub fn break_what_is_derived(&mut self, mut random: impl FnMut() -> usize, half_made: usize) {
        for list in 0..=LISTS {
            if random() % 3 == 0 {
                self.first[list] = random() as u32;
            }
        }
        for index in 0..self.page_count * PER_PAGE {
            let (next, previous) = (random() as u32, random() as u32);
            let place = self.place_mut(index);
            (place.next, place.previous) = (next, previous);
        }
        self.open_count = random() as u32;
        for users in self.users.values_mut() {
            users.all = random() as u32;
        }
        let free = (0..self.page_count * PER_PAGE).filter(|&index| self.place(index).entry.is_free()).nth(half_made);
        if let Some(index) = free {
            let entry = self.all().next().copied().unwrap_or(ObjectFdEntry::empty());
            self.place_mut(index).entry = entry;
        }
        self.page_count = random() % (3 * PAGES);
    }
}
