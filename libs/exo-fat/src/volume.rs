//! Files and directories, by their path.

use crate::directory::{check_name, dots, Entry, Format, PLACE};
use crate::mount::{mount, Mounted, Root};
use crate::space::{Chain, Kind, Room};
use crate::store::Disk;
use crate::{Error, Result};
use alloc::string::String;
use alloc::vec::Vec;
use core::ops::Range;

/// Longest directory that is read: 65,536 places for FAT, as the format says; the same here for exFAT,
/// that allows more.
pub(crate) const LARGEST_DIRECTORY: usize = 65_536 * PLACE;
const LARGEST_FAT_FILE: u64 = u32::MAX as u64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Space {
    pub total: u64,
    pub free: u64,
}

/// Where the places of a directory are. No cluster: the fixed root of FAT12 and FAT16.
#[derive(Clone)]
struct Directory {
    clusters: Vec<u32>,
    /// Its own entry, and the clusters of the directory that has it.
    owner: Option<(Vec<u32>, Entry)>,
}

impl Directory {
    /// Cluster that `..` gives to a directory in this one: 0 for the root.
    fn as_parent(&self) -> u32 {
        self.owner.as_ref().and_then(|_| self.clusters.first().copied()).unwrap_or(0)
    }
}

/// The file in use. Its size and its date are written when somebody asks for another one.
struct Current {
    path: String,
    parent: Directory,
    entry: Entry,
    is_changed: bool,
    /// Number and place of a cluster of the file, to go on from there.
    known: Option<(u32, u32)>,
}

pub struct Volume<D: Disk> {
    room: Room<D>,
    format: Format,
    root: Root,
    was_dirty: bool,
    is_marked: bool,
    current: Option<Current>,
}

/// What a path leads to: the directory that has its last part, that part, and its entry if there is one.
type Found<'p> = (Directory, &'p str, Option<Entry>);

fn parts(path: &str) -> impl Iterator<Item = &str> {
    path.split('/').filter(|part| !part.is_empty())
}

impl<D: Disk> Volume<D> {
    /// Finds the first volume of the disk. The disk comes back if there is none.
    pub fn mount(disk: D) -> core::result::Result<Self, (Error, D)> {
        let Mounted { room, format, root, was_dirty } = mount(disk)?;
        Ok(Self { room, format, root, was_dirty, is_marked: false, current: None })
    }

    /// The disk was unplugged in the middle of something, and nobody has checked it since.
    pub const fn was_dirty(&self) -> bool {
        self.was_dirty
    }

    pub const fn kind(&self) -> &'static str {
        match self.room.layout.kind {
            Kind::Fat12 => "FAT12",
            Kind::Fat16 => "FAT16",
            Kind::Fat32 => "FAT32",
            Kind::ExFat => "exFAT",
        }
    }

    pub fn disk(&mut self) -> &mut D {
        &mut self.room.store.disk
    }

    pub fn space(&mut self) -> Result<Space> {
        let cluster = u64::from(self.room.layout.cluster);
        let free = u64::from(self.room.count_free()?) * cluster;
        Ok(Space { total: u64::from(self.room.layout.clusters) * cluster, free })
    }

    /// Clusters that `size` bytes need.
    fn count(&self, size: u64) -> Result<u32> {
        u32::try_from(size.div_ceil(self.room.layout.cluster.into())).map_err(|_| Error::TooLarge)
    }

    fn clusters_of(&mut self, entry: &Entry) -> Result<Vec<u32>> {
        if entry.chain.in_a_row {
            let count = self.count(entry.size)?;
            return self.room.list(entry.chain, count);
        }
        self.room.whole(entry.chain.first)
    }

    // ── Directories ──────────────────────────────────────────────────────────

    fn top(&mut self) -> Result<Directory> {
        let clusters = match self.root {
            Root::Fixed { .. } => Vec::new(),
            Root::Cluster(first) => self.room.whole_directory(first)?,
        };
        Ok(Directory { clusters, owner: None })
    }

    fn enter(&mut self, parent: &Directory, entry: Entry) -> Result<Directory> {
        if !entry.is_directory {
            return Err(Error::NotDirectory);
        }
        let (clusters, is_good) = if self.room.layout.kind == Kind::ExFat {
            // The chain can be longer: cut while it grew.
            let count = self.count(entry.size)?;
            if entry.size > LARGEST_DIRECTORY as u64 {
                return Err(Error::Damaged);
            }
            let clusters = self.room.list(entry.chain, count)?;
            let is_good = clusters.len() == count as usize;
            (clusters, is_good)
        } else {
            let clusters = self.room.whole_directory(entry.chain.first)?;
            let is_good = !clusters.is_empty();
            (clusters, is_good)
        };
        if is_good {
            Ok(Directory { clusters, owner: Some((parent.clusters.clone(), entry)) })
        } else {
            Err(Error::Damaged)
        }
    }

    fn place_at(&self, directory: &[u32], place: usize) -> Result<u64> {
        let (offset, cluster) = (place * PLACE, self.room.layout.cluster as usize);
        match self.root {
            Root::Fixed { at, size } if directory.is_empty() => {
                Some(at + offset as u64).filter(|_| (offset as u64) < size).ok_or(Error::Damaged)
            }
            _ => {
                let number = *directory.get(offset / cluster).ok_or(Error::Damaged)?;
                Ok(self.room.cluster_at(number)? + (offset % cluster) as u64)
            }
        }
    }

    fn places_of(&mut self, directory: &Directory) -> Result<Vec<u8>> {
        if directory.clusters.is_empty() {
            let Root::Fixed { at, size } = self.root else { return Ok(Vec::new()) };
            let mut bytes = alloc::vec![0; size as usize];
            self.room.store.read(at, &mut bytes)?;
            return Ok(bytes);
        }
        let cluster = self.room.layout.cluster as usize;
        let most = LARGEST_DIRECTORY.div_ceil(cluster);
        let mut bytes = alloc::vec![0; directory.clusters.len().min(most) * cluster];
        for (part, number) in bytes.chunks_mut(cluster).zip(&directory.clusters) {
            let at = self.room.cluster_at(*number)?;
            self.room.store.read(at, part)?;
            // Nothing is used after the first place that never was.
            if part.chunks_exact(PLACE).any(|place| place[0] == 0) {
                break;
            }
        }
        Ok(bytes)
    }

    fn find(&mut self, directory: &Directory, name: &str) -> Result<Option<Entry>> {
        let places = self.places_of(directory)?;
        Ok(self.format.read(&places).into_iter().find(|entry| self.format.same(&entry.name, name)))
    }

    /// `None`: the root. `through` gets the first cluster of every directory on the way.
    fn walk<'p>(&mut self, path: &'p str, through: &mut Vec<u32>) -> Result<Option<Found<'p>>> {
        let mut directory = self.top()?;
        let mut names = parts(path).peekable();
        while let Some(name) = names.next() {
            let entry = self.find(&directory, name)?;
            if names.peek().is_none() {
                return Ok(Some((directory, name, entry)));
            }
            let entry = entry.ok_or(Error::NotFound)?;
            through.push(entry.chain.first);
            directory = self.enter(&directory, entry)?;
        }
        Ok(None)
    }

    /// Finds room for the places of an entry, and writes them.
    fn insert(&mut self, directory: &mut Directory, entry: &mut Entry) -> Result<()> {
        let mut places = self.places_of(directory)?;
        let new = self.format.write(entry, &places);
        let count = new.len() / PLACE;
        let end = places.chunks_exact(PLACE).position(|place| place[0] == 0).unwrap_or(places.len() / PLACE);
        // Places given back by others, or those after the last one.
        let (mut free, mut first) = (0, None);
        for (i, place) in places.chunks_exact(PLACE).take(end).enumerate() {
            free = if self.format.is_unused(place[0]) { free + 1 } else { 0 };
            if free == count {
                first = Some(i + 1 - count);
                break;
            }
        }
        let first = match first {
            Some(first) => first,
            None => {
                let first = end - free;
                while (first + count) * PLACE > places.len() {
                    self.grow(directory, places.len())?;
                    places.resize(directory.clusters.len() * self.room.layout.cluster as usize, 0);
                }
                // What follows the end was never cleared.
                if (first + count) * PLACE < places.len() {
                    let at = self.place_at(&directory.clusters, first + count)?;
                    self.room.store.write(at, &[0])?;
                }
                first
            }
        };
        for (i, place) in new.chunks_exact(PLACE).enumerate() {
            let at = self.place_at(&directory.clusters, first + i)?;
            self.room.store.write(at, place)?;
        }
        (entry.first, entry.places) = (first, count);
        Ok(())
    }

    /// Adds an empty cluster to a directory that has `size` bytes.
    fn grow(&mut self, directory: &mut Directory, size: usize) -> Result<()> {
        if matches!(self.root, Root::Fixed { .. }) && directory.clusters.is_empty() || size >= LARGEST_DIRECTORY {
            return Err(Error::NoSpace);
        }
        // Empty before anything leads to it.
        let new = self.room.take(1, 0)?[0];
        self.room.clear(new)?;
        if let Some((_, entry)) = directory.owner.as_mut().filter(|(_, entry)| entry.chain.in_a_row) {
            self.room.link(&directory.clusters)?;
            entry.chain.in_a_row = false;
        }
        if let Some(&last) = directory.clusters.last() {
            self.room.set(last, new)?;
        }
        directory.clusters.push(new);
        if self.room.layout.kind != Kind::ExFat {
            return Ok(());
        }
        // The size of a directory is in its own entry, except for the root.
        let first = directory.clusters[0];
        let Some((parent, entry)) = &mut directory.owner else { return Ok(()) };
        entry.size += u64::from(self.room.layout.cluster);
        (entry.written, entry.chain.first) = (entry.size, first);
        let (parent, entry) = (parent.clone(), entry.clone());
        self.room.store.write_back()?;
        self.update(&parent, &entry)
    }

    /// Writes again the places of an entry whose size, clusters or date have changed.
    fn update(&mut self, directory: &[u32], entry: &Entry) -> Result<()> {
        let mut places = alloc::vec![0; entry.places * PLACE];
        for (i, place) in places.chunks_exact_mut(PLACE).enumerate() {
            let at = self.place_at(directory, entry.first + i)?;
            self.room.store.read(at, place)?;
        }
        self.format.update(&mut places, entry);
        for (i, place) in places.chunks_exact(PLACE).enumerate() {
            let at = self.place_at(directory, entry.first + i)?;
            self.room.store.write(at, place)?;
        }
        Ok(())
    }

    fn erase(&mut self, directory: &Directory, entry: &Entry) -> Result<()> {
        for i in 0..entry.places {
            let at = self.place_at(&directory.clusters, entry.first + i)?;
            let mut byte = [0];
            self.room.store.read(at, &mut byte)?;
            self.room.store.write(at, &[self.format.removed(byte[0])])?;
        }
        Ok(())
    }

    fn is_empty(&mut self, parent: &Directory, entry: &Entry) -> Result<bool> {
        let directory = self.enter(parent, entry.clone())?;
        let places = self.places_of(&directory)?;
        Ok(self.format.read(&places).is_empty())
    }

    // ── Changes ──────────────────────────────────────────────────────────────

    /// To be called before anything is written: says on the disk that it is in use.
    fn begin(&mut self) -> Result<()> {
        if self.room.store.disk.is_read_only() {
            return Err(Error::ReadOnly);
        }
        if !self.is_marked {
            self.is_marked = true;
            self.mark(true)?;
            self.room.store.write_back()?;
        }
        Ok(())
    }

    fn mark(&mut self, is_dirty: bool) -> Result<()> {
        const FLAGS: u64 = 106;
        // Somebody has to check it: that must not be forgotten.
        let is_dirty = is_dirty || self.was_dirty;
        let bit = match self.room.layout.kind {
            Kind::Fat12 => return Ok(()),
            Kind::Fat16 => 0x8000,
            Kind::Fat32 => 0x0800_0000,
            Kind::ExFat => {
                let mut flags = [0];
                self.room.store.read(FLAGS, &mut flags)?;
                return self.room.store.write(FLAGS, &[flags[0] & !2 | u8::from(is_dirty) << 1]);
            }
        };
        let flags = self.room.get(1)?;
        self.room.set(1, if is_dirty { flags & !bit } else { flags | bit })
    }

    /// Writes the size and the date of the file in use. Its contents are there already, and its clusters
    /// go first: cut before the end, the file is as it was.
    pub fn commit(&mut self) -> Result<()> {
        self.room.store.write_back()?;
        let changed = self.current.as_ref().filter(|current| current.is_changed);
        let Some((parent, entry)) = changed.map(|current| (current.parent.clusters.clone(), current.entry.clone())) else {
            return Ok(());
        };
        self.update(&parent, &entry)?;
        self.room.store.write_back()?;
        if let Some(current) = &mut self.current {
            current.is_changed = false;
        }
        Ok(())
    }

    /// Everything is on the disk: it can be unplugged.
    pub fn sync(&mut self) -> Result<()> {
        self.commit()?;
        if !self.is_marked {
            return Ok(());
        }
        if let Some(at) = self.room.layout.info {
            let free = self.room.free.unwrap_or(u32::MAX);
            self.room.store.write(at + 488, &free.to_le_bytes())?;
        }
        self.room.store.write_back()?;
        self.room.store.disk.flush()?;
        self.mark(false)?;
        self.room.store.write_back()?;
        self.room.store.disk.flush()?;
        self.is_marked = false;
        Ok(())
    }

    // ── Files ────────────────────────────────────────────────────────────────

    /// Makes `path` the file in use, and gives its entry.
    fn choose(&mut self, path: &str) -> Result<Entry> {
        if let Some(current) = self.current.as_ref().filter(|current| current.path == path) {
            return Ok(current.entry.clone());
        }
        self.leave()?;
        let (parent, _, entry) = self.walk(path, &mut Vec::new())?.ok_or(Error::IsDirectory)?;
        let entry = entry.ok_or(Error::NotFound)?;
        self.current =
            Some(Current { path: String::from(path), parent, entry: entry.clone(), is_changed: false, known: None });
        Ok(entry)
    }

    /// No file is in use any more.
    fn leave(&mut self) -> Result<()> {
        self.commit()?;
        self.current = None;
        Ok(())
    }

    /// The entry of a file or a directory. The root has no name.
    pub fn stat(&mut self, path: &str) -> Result<Entry> {
        if parts(path).next().is_none() {
            return Ok(Entry { id: 1, ..Entry::new("", true, 0) });
        }
        let mut entry = self.choose(path)?;
        let directory = self.current.as_ref().and_then(|current| current.parent.clusters.first()).copied();
        entry.id = (u64::from(directory.unwrap_or(0)) + 1) << 32 | entry.first as u64;
        Ok(entry)
    }

    pub fn list(&mut self, path: &str) -> Result<Vec<Entry>> {
        self.leave()?;
        let directory = match self.walk(path, &mut Vec::new())? {
            None => self.top()?,
            Some((parent, _, entry)) => self.enter(&parent, entry.ok_or(Error::NotFound)?)?,
        };
        let places = self.places_of(&directory)?;
        Ok(self.format.read(&places))
    }

    /// Number and place of the cluster `index` of the file in use, or of its last one if it has less.
    fn locate(&mut self, index: u32) -> Result<Option<(u32, u32)>> {
        let current = self.current.as_ref().ok_or(Error::NotFound)?;
        let (chain, size) = (current.entry.chain, current.entry.size);
        if chain.first == 0 {
            return Ok(None);
        }
        if chain.in_a_row {
            let index = index.min(self.count(size)?.saturating_sub(1));
            let cluster = chain.first.checked_add(index).ok_or(Error::Damaged)?;
            return self.room.cluster_at(cluster).map(|_| Some((index, cluster)));
        }
        let (mut at, mut cluster) = current.known.filter(|(at, _)| *at <= index).unwrap_or((0, chain.first));
        self.room.cluster_at(cluster)?;
        while at < index {
            let Some(next) = self.room.after(cluster)? else { break };
            (at, cluster) = (at + 1, next);
            if at > self.room.layout.clusters {
                return Err(Error::Damaged);
            }
        }
        if let Some(current) = &mut self.current {
            current.known = Some((at, cluster));
        }
        Ok(Some((at, cluster)))
    }

    /// Cuts `size` bytes at `offset` of the file in use in pieces that are each in one piece on the disk:
    /// where each is, and which of the bytes it holds.
    fn pieces(&mut self, offset: u64, size: usize) -> Result<Vec<(u64, Range<usize>)>> {
        let cluster = u64::from(self.room.layout.cluster);
        let mut found: Vec<(u64, Range<usize>)> = Vec::new();
        let mut done = 0;
        while done < size {
            let at = offset + done as u64;
            let index = u32::try_from(at / cluster).map_err(|_| Error::Damaged)?;
            let number = self.locate(index)?.filter(|(found, _)| *found == index).ok_or(Error::Damaged)?.1;
            let start = self.room.cluster_at(number)? + at % cluster;
            let end = (done as u64 + cluster - at % cluster).min(size as u64) as usize;
            match found.last_mut() {
                Some((first, part)) if *first + part.len() as u64 == start => part.end = end,
                _ => found.push((start, done..end)),
            }
            done = end;
        }
        Ok(found)
    }

    /// Reads a file from `offset`. Returns how many bytes there were.
    pub fn read(&mut self, path: &str, offset: u64, out: &mut [u8]) -> Result<usize> {
        let entry = self.choose(path)?;
        if entry.is_directory {
            return Err(Error::IsDirectory);
        }
        let there = |end: u64| end.saturating_sub(offset).min(out.len() as u64) as usize;
        let size = there(entry.size);
        let on_disk = if self.room.layout.kind == Kind::ExFat { there(entry.written) } else { size };
        for (at, part) in self.pieces(offset, on_disk)? {
            self.room.store.read_file(at, &mut out[part])?;
        }
        out[on_disk..size].fill(0);
        Ok(size)
    }

    /// Gives the file in use enough clusters for `size` bytes.
    fn extend(&mut self, size: u64) -> Result<()> {
        let count = self.count(size)?;
        if count == 0 {
            return Ok(());
        }
        let (have, last) = self.locate(count - 1)?.map_or((0, 0), |(index, cluster)| (index + 1, cluster));
        if have >= count {
            return Ok(());
        }
        let chain = self.current.as_ref().map(|current| current.entry.chain).ok_or(Error::NotFound)?;
        let new = self.room.take(count - have, if chain.in_a_row { 0 } else { last })?;
        if chain.in_a_row {
            // It cannot be in a row any more: the table has to say what follows what.
            let clusters = self.room.list(chain, have)?;
            self.room.link(&clusters)?;
            self.room.set(last, new[0])?;
        }
        if let Some(current) = &mut self.current {
            current.entry.chain = Chain { first: if chain.first == 0 { new[0] } else { chain.first }, in_a_row: false };
            current.is_changed = true;
        }
        Ok(())
    }

    /// Fills with zeros what is between `from` and `end`.
    fn fill(&mut self, from: u64, end: u64) -> Result<()> {
        const PART: u64 = 64 * 1024;
        let zeros = alloc::vec![0u8; PART.min(end.saturating_sub(from)) as usize];
        let mut at = from;
        while at < end {
            let size = PART.min(end - at) as usize;
            for (place, part) in self.pieces(at, size)? {
                self.room.store.write_file(place, &zeros[part])?;
            }
            at += size as u64;
        }
        Ok(())
    }

    /// The entry of a file that is going to have `size` bytes, if it can change.
    fn change(&mut self, path: &str, size: u64) -> Result<Entry> {
        let entry = self.choose(path)?;
        if entry.is_directory {
            return Err(Error::IsDirectory);
        }
        if entry.is_read_only {
            return Err(Error::ReadOnly);
        }
        if self.room.layout.kind != Kind::ExFat && size > LARGEST_FAT_FILE {
            return Err(Error::TooLarge);
        }
        self.begin()?;
        Ok(entry)
    }

    /// Writes in a file from `offset`; it grows if needed.
    pub fn write(&mut self, path: &str, offset: u64, data: &[u8], now: i64) -> Result<()> {
        let end = offset.checked_add(data.len() as u64).ok_or(Error::TooLarge)?;
        let entry = self.change(path, end)?;
        if data.is_empty() {
            return Ok(());
        }
        let size = entry.size.max(end);
        self.extend(size)?;
        let written = if self.room.layout.kind == Kind::ExFat { entry.written } else { entry.size };
        self.fill(written, offset)?;
        for (at, part) in self.pieces(offset, data.len())? {
            self.room.store.write_file(at, &data[part])?;
        }
        if let Some(current) = &mut self.current {
            (current.entry.size, current.entry.written, current.entry.modified) = (size, written.max(end), now);
            current.is_changed = true;
        }
        Ok(())
    }

    pub fn set_size(&mut self, path: &str, size: u64, now: i64) -> Result<()> {
        let entry = self.change(path, size)?;
        let is_exfat = self.room.layout.kind == Kind::ExFat;
        let mut clusters = Vec::new();
        if size < entry.size {
            clusters = self.clusters_of(&entry)?;
        } else {
            self.extend(size)?;
            if !is_exfat {
                self.fill(entry.size, size)?;
            }
        }
        let kept = (self.count(size)? as usize).min(clusters.len());
        let Some(current) = &mut self.current else { return Err(Error::NotFound) };
        (current.entry.size, current.entry.modified, current.is_changed) = (size, now, true);
        current.entry.written = if is_exfat { entry.written.min(size) } else { size };
        if size >= entry.size {
            return Ok(());
        }
        // The entry first: clusters without a file are only lost room.
        current.known = None;
        if kept == 0 {
            current.entry.chain = Chain { first: 0, in_a_row: false };
        }
        self.commit()?;
        if kept > 0 && !entry.chain.in_a_row {
            self.room.end_at(clusters[kept - 1])?;
        }
        self.room.give_back(&clusters[kept..])?;
        self.room.store.write_back()
    }

    // ── Names ────────────────────────────────────────────────────────────────

    /// Creates an empty file or a directory.
    pub fn create(&mut self, path: &str, is_directory: bool, now: i64) -> Result<()> {
        self.leave()?;
        let (mut parent, name, found) = self.walk(path, &mut Vec::new())?.ok_or(Error::Exists)?;
        if found.is_some() {
            return Err(Error::Exists);
        }
        check_name(name)?;
        self.begin()?;
        let mut entry = Entry::new(name, is_directory, now);
        if is_directory {
            let first = self.room.take(1, 0)?[0];
            entry.chain.first = first;
            self.room.clear(first)?;
            if self.room.layout.kind == Kind::ExFat {
                entry.size = self.room.layout.cluster.into();
                entry.written = entry.size;
            } else {
                let at = self.room.cluster_at(first)?;
                self.room.store.write(at, &dots(first, parent.as_parent(), now))?;
            }
            self.room.store.write_back()?;
        }
        let inserted = self.insert(&mut parent, &mut entry);
        if inserted.is_err() && entry.chain.first != 0 {
            self.room.give_back(&[entry.chain.first])?;
        }
        self.room.store.write_back()?;
        inserted
    }

    /// Removes a file, or an empty directory.
    pub fn remove(&mut self, path: &str, is_directory: bool) -> Result<()> {
        self.leave()?;
        let (parent, _, entry) = self.walk(path, &mut Vec::new())?.ok_or(Error::IsDirectory)?;
        let entry = entry.ok_or(Error::NotFound)?;
        match (entry.is_directory, is_directory) {
            (true, false) => return Err(Error::IsDirectory),
            (false, true) => return Err(Error::NotDirectory),
            (true, true) if !self.is_empty(&parent, &entry)? => return Err(Error::NotEmpty),
            _ => {}
        }
        if entry.is_read_only {
            return Err(Error::ReadOnly);
        }
        let clusters = self.clusters_of(&entry)?;
        self.begin()?;
        self.erase(&parent, &entry)?;
        self.room.store.write_back()?;
        self.room.give_back(&clusters)?;
        self.room.store.write_back()
    }

    /// Gives another path to a file or a directory. A file that is there already is replaced.
    pub fn rename(&mut self, from: &str, to: &str, now: i64) -> Result<()> {
        self.leave()?;
        let (parent, _, entry) = self.walk(from, &mut Vec::new())?.ok_or(Error::IsDirectory)?;
        let entry = entry.ok_or(Error::NotFound)?;
        let mut through = Vec::new();
        let (mut new_parent, name, target) = self.walk(to, &mut through)?.ok_or(Error::Exists)?;
        check_name(name)?;
        if entry.is_directory && through.contains(&entry.chain.first) {
            return Err(Error::BadName);
        }
        let same_directory = parent.clusters == new_parent.clusters;
        // The same entry, maybe with other capitals.
        let target = target.filter(|target| !(same_directory && target.first == entry.first));
        let mut replaced = Vec::new();
        if let Some(target) = &target {
            match (entry.is_directory, target.is_directory) {
                (true, false) => return Err(Error::NotDirectory),
                (false, true) => return Err(Error::IsDirectory),
                (true, true) if !self.is_empty(&new_parent, target)? => return Err(Error::NotEmpty),
                _ if target.is_read_only => return Err(Error::ReadOnly),
                _ => {}
            }
            replaced = self.clusters_of(target)?;
        }
        self.begin()?;
        // The new name first: for a moment there are two, never none.
        if let Some(target) = target {
            let (first, places) = (target.first, target.places);
            self.update(&new_parent.clusters, &Entry { first, places, ..entry.clone() })?;
        } else {
            let mut new = Entry { name: String::from(name), ..entry.clone() };
            let inserted = self.insert(&mut new_parent, &mut new);
            if inserted.is_err() {
                self.room.store.write_back()?;
                return inserted;
            }
        }
        self.room.store.write_back()?;
        self.erase(&parent, &entry)?;
        self.room.store.write_back()?;
        if entry.is_directory && !same_directory && self.room.layout.kind != Kind::ExFat {
            let at = self.room.cluster_at(entry.chain.first)?;
            self.room.store.write(at, &dots(entry.chain.first, new_parent.as_parent(), now))?;
        }
        self.room.give_back(&replaced)?;
        self.room.store.write_back()
    }
}
