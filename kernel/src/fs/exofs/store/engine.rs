//! What the store knows, and what a save does to it.

use crate::memory::utils::map::Map;
use alloc::sync::Arc;
use alloc::vec::Vec;

use super::checkpoint::reserve;
use super::disk::{Disk, Writer};
use super::format::{self, new_batch, read_table, seal_log, sum, write_table, Bytes, Place, Record, Root, Run, BATCH, BLOCK, PLACES_AT_ONCE, TABLE};
use super::load::Found;
use super::page::Page;
use super::past::{Left, Past};
use super::space::Space;
use crate::fs::exofs::core::{BlobId, ExofsError, ExofsResult};
use crate::fs::exofs::recovery::boot_recovery::BlockDevice;
use crate::fs::exofs::syscall::attributes::Attributes;
use crate::scheduler::sync::spinlock::SpinLock;

/// Blocks of the largest content that needs no table: its record says where they are.
const DIRECT: u64 = 8;

/// A content that the disk has.
#[derive(Clone, Debug, Default)]
pub(super) struct Content {
    pub size: u64,
    /// Where its blocks are or, for a large one, its tables. As many as the size needs.
    pub places: Vec<Place>,
    /// Another one at each save.
    pub version: u64,
    /// How many points there were when it was saved (`past.rs`).
    pub since: u32,
}

pub(super) fn blocks_of(size: u64) -> u64 {
    size.div_ceil(BLOCK as u64)
}

/// True if a content of this size has tables.
pub(super) fn has_tables(size: u64) -> bool {
    blocks_of(size) > DIRECT
}

/// How many places the record of a content of this size has.
pub(super) fn places_of(size: u64) -> u64 {
    if has_tables(size) { blocks_of(size).div_ceil(TABLE as u64) } else { blocks_of(size) }
}

pub(super) type Table = Arc<[Place; TABLE]>;

/// The last tables that were read or written.
#[derive(Default)]
pub(super) struct Tables {
    /// Each with [`mark_of`] it, from when it was read or made.
    known: Map<u64, (Table, u64)>,
    /// The next one to leave is after this one.
    hand: u64,
}

impl Tables {
    const MOST: usize = 1024;

    /// As if something had changed one bit of each.
    #[cfg(test)]
    pub fn damage(&mut self) {
        self.known.values_mut().for_each(|(table, _)| Arc::make_mut(table)[3].block ^= 1 << 9);
    }

    fn keep(&mut self, block: u64, table: Table) {
        while self.known.len() >= Self::MOST {
            let next = self.known.range(self.hand..).next().or_else(|| self.known.first_key_value()).map(|(&block, _)| block);
            let Some(next) = next else { break };
            self.known.remove(&next);
            self.hand = next + 1;
        }
        let mark = mark_of(&table);
        self.known.insert(block, (table, mark));
    }
}

/// Another one for another table: not as sure as its checksum, and ten times as fast. Nobody tries to deceive it, and one bit is enough.
fn mark_of(table: &Table) -> u64 {
    table.iter().fold(0, |mark: u64, place| {
        let mark = mark.rotate_left(7) ^ place.block;
        mark.rotate_left(7) ^ (u64::from(place.sum) << 32 | u64::from(place.born))
    })
}

pub(super) struct State {
    /// `None`: nothing was ever saved on this disk.
    pub root: Option<Root>,
    pub contents: Map<BlobId, Content>,
    /// With their `since`.
    pub rights: Map<BlobId, (u32, Attributes)>,
    /// Former versions, for the points.
    pub past: Past,
    /// The contents that have another number as former versions (`versions.rs`), and this number first.
    pub versions: Map<BlobId, BlobId>,
    pub space: Space,
    /// Free once the next save is there to stay: the disk may still refer to them, since a save has failed.
    pub leaving: Vec<Run>,
    /// The next save: its number, and where it goes in the log.
    pub sequence: u64,
    pub log_at: u64,
    /// A save has failed half-way: nobody knows which root or which end of the log the disk has.
    pub is_in_doubt: bool,
    /// Between the start and the end of a save. One that starts with it finds what a fault of the kernel has left.
    pub(super) is_saving: bool,
    /// How many times all of it was read again ([`Store::read_again`]).
    pub(super) turn: u64,
    /// Bytes of all the records of the contents and of their rights, without the past.
    pub records: u64,
    /// The clock of the store when it was last written, and the one of the machine at this instant, in ns.
    clock: (u64, u64),
    /// What the last record of a checkpoint has said of the next one.
    pub until: Option<u32>,
    /// See [`Record::Look`].
    pub must_look: bool,
    pub version: u64,
    /// Blocks of the checkpoint, or ends of the log, of which neither copy was good.
    pub damaged: u64,
    /// When a wrong block has made it read all again, for the last time.
    doubted: Option<u64>,
    pub(super) tables: Tables,
}

impl State {
    pub fn new() -> Self {
        Self {
            root: None, contents: Map::new(), rights: Map::new(), past: Past::default(), versions: Map::new(), space: Space::new(), leaving: Vec::new(), sequence: 1, log_at: 0,
            is_in_doubt: false, is_saving: false, turn: 0, records: 0, clock: (0, machine_ns()), until: None, must_look: false, version: 0, damaged: 0, doubted: None, tables: Tables::default(),
        }
    }

    pub fn put(&mut self, blob: BlobId, mut content: Content) {
        self.version += 1;
        content.version = self.version;
        self.records += record_size(&content);
        let now = content.since;
        if let Some(old) = self.contents.insert(blob, content) {
            self.records -= record_size(&old);
            self.past.keep_content(blob, now, old);
        }
        self.past.is_other = true;
    }

    /// `rights`: with their `since`.
    pub fn put_rights(&mut self, blob: BlobId, rights: Option<(u32, Attributes)>) {
        let (now, had) = match rights {
            Some(rights) => {
                self.records += RIGHTS_SIZE;
                (rights.0, self.rights.insert(blob, rights))
            }
            None => (self.past.last, self.rights.remove(&blob)),
        };
        if let Some(had) = had {
            self.records -= RIGHTS_SIZE;
            self.past.keep_rights(blob, now, had);
        }
        self.past.is_other = true;
    }

    /// Its rights go with it.
    pub fn remove(&mut self, blob: &BlobId) {
        if let Some(old) = self.contents.remove(blob) {
            self.records -= record_size(&old);
            self.past.keep_content(*blob, self.past.last, old);
        }
        self.put_rights(*blob, None);
    }

    /// The content that has this number, or had it at the point that the number tells.
    pub fn find(&self, blob: &BlobId) -> Option<&Content> {
        match super::versions::point_of(blob) {
            None => self.contents.get(blob),
            Some(point) => self.at(point, self.versions.get(blob)?),
        }
    }

    /// A content as the point `number` sees it.
    pub fn at(&self, number: u32, blob: &BlobId) -> Option<&Content> {
        if !self.past.has(number) {
            return None;
        }
        self.contents.get(blob).filter(|content| content.since < number).or_else(|| self.past.content(number, blob))
    }

    pub fn set_clock(&mut self, seconds: u64) {
        self.clock = (seconds, machine_ns());
    }

    /// Seconds that this store was in use, since it was made.
    pub fn clock_now(&self) -> u64 {
        self.clock.0 + machine_ns().saturating_sub(self.clock.1) / 1_000_000_000
    }

    /// Blocks of one copy of a checkpoint that has this and `more` bytes of records, with some room for what its own blocks
    /// change.
    pub(super) fn checkpoint_blocks(&self, more: u64) -> u64 {
        const FREE_SIZE: u64 = 17;
        let runs = (self.space.pieces() + 4 * format::PIECES + self.leaving.len()) as u64;
        // A block may end before a record that does not fit: a quarter at most stays empty.
        let bytes = self.records + self.past.records() + more + runs * FREE_SIZE;
        bytes.div_ceil((BLOCK - BATCH) as u64 * 3 / 4) + 1
    }
}

pub(super) const RIGHTS_SIZE: u64 = 1 + 4 + super::format::RIGHTS as u64;

/// The clock of the machine, that starts with it.
#[cfg(not(test))]
fn machine_ns() -> u64 {
    crate::scheduler::timer::monotonic_ns()
}

#[cfg(test)]
pub(super) static TEST_NS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

#[cfg(test)]
fn machine_ns() -> u64 {
    TEST_NS.load(core::sync::atomic::Ordering::Relaxed)
}

pub(super) fn record_size(content: &Content) -> u64 {
    let (places, more) = (content.places.len() as u64, content.places.len() as u64 / (PLACES_AT_ONCE as u64 - 1));
    // Each one but the first says a place again: see `CheckpointWriter::content`.
    51 * (more + 1) + 16 * (places + more)
}

/// A content as a save finds it: its new size, and its blocks that are not those of the disk.
pub struct Change {
    pub blob: BlobId,
    pub size: u64,
    /// Blocks at the start that are still those of the disk, unless `blocks` tells another one. After them, a block that is not
    /// told is all zeros: the content has been shorter for a while.
    pub kept: u64,
    /// Number of the block and its bytes, `None` for zeros. In order, and all of them inside of the size.
    pub blocks: Vec<(u64, Option<Page>)>,
    /// Refused if it would take the last blocks, that the lists of names and the checkpoints need.
    pub is_file: bool,
}

/// All that becomes real together.
#[derive(Default)]
pub struct Save<'a> {
    pub changes: &'a [Change],
    pub gone: &'a [BlobId],
    /// New rights of files, `None`: they have none any more.
    pub rights: &'a [(BlobId, Option<Attributes>)],
}

pub struct Store {
    pub(super) disk: Disk,
    pub(super) state: SpinLock<State>,
}

/// The state of the disk once a save is done, before it is.
#[derive(Default)]
pub(super) struct Plan {
    pub contents: Vec<(BlobId, Content)>,
    pub taken: Vec<Run>,
    pub left: Left,
    tables: Vec<(u64, Table)>,
    pub records: Vec<Record>,
    /// That of the state that `taken` comes from.
    pub(super) turn: u64,
}

/// Gives the blocks of `runs` one after the other.
struct Giver<'a>(core::slice::Iter<'a, Run>, Run);

impl Giver<'_> {
    fn next(&mut self) -> ExofsResult<u64> {
        while self.1.count == 0 {
            self.1 = *self.0.next().ok_or(ExofsError::InternalError)?;
        }
        self.1 = Run { start: self.1.start + 1, count: self.1.count - 1 };
        Ok(self.1.start - 1)
    }
}

impl Store {
    /// The store of a disk: what it has, or nothing if it is new.
    pub fn open(device: Arc<dyn BlockDevice>) -> ExofsResult<Self> {
        let disk = Disk::new(device)?;
        let (state, is_converted) = match super::load::load(&disk)? {
            Found::It(state) => (state, false),
            // A new disk is written by its first save.
            Found::Unfinished => (State::new(), false),
            // Of the system before this one, or new.
            Found::Nothing => super::convert::convert(&disk)?.map_or((State::new(), false), |state| (state, true)),
        };
        let store = Self { disk, state: SpinLock::new(state) };
        if is_converted {
            store.checkpoint_with(None).map_err(|(error, _)| error)?;
        }
        store.end_new_disk()?;
        Ok(store)
    }

    // ── Reading ──────────────────────────────────────────────────────────────

    /// Size of a content, and a number that changes each time it is saved.
    pub fn content(&self, blob: &BlobId) -> Option<(u64, u64)> {
        self.state.lock().find(blob).map(|content| (content.size, content.version))
    }

    pub(super) fn table(&self, place: Place) -> ExofsResult<Table> {
        if place == Place::NOWHERE {
            return Arc::try_new([Place::NOWHERE; TABLE]).map_err(|_| ExofsError::NoMemory);
        }
        let known = self.state.lock().tables.known.get(&place.block).cloned();
        // One that was damaged in memory is read again: a save would write what it says, with a new checksum.
        if let Some((table, _)) = known.filter(|(table, mark)| mark_of(table) == *mark) {
            return Ok(table);
        }
        if place.block == 0 {
            return Err(ExofsError::ChecksumMismatch);
        }
        let bytes = self.disk.read_one(place.block)?;
        if sum(&bytes[..]) != place.sum {
            return Err(ExofsError::ChecksumMismatch);
        }
        let table = Arc::try_new(read_table(&bytes)).map_err(|_| ExofsError::NoMemory)?;
        self.state.lock().tables.keep(place.block, table.clone());
        Ok(table)
    }

    /// The same, for a save. One that cannot be read must not stop it, nor those of all the other files: what it said is lost.
    fn table_to_change(&self, place: Place) -> ExofsResult<Table> {
        const TURNS: usize = 3;
        let mut result = self.table(place);
        for _ in 1..TURNS {
            if !matches!(result, Err(ExofsError::ChecksumMismatch | ExofsError::IoError)) {
                break;
            }
            result = self.table(place);
        }
        match result {
            Err(ExofsError::ChecksumMismatch | ExofsError::IoError) => {
                let mut state = self.state.lock();
                state.damaged += 1;
                // The next start finds the blocks that it named.
                state.must_look = true;
                drop(state);
                Arc::try_new([Place::LOST; TABLE]).map_err(|_| ExofsError::NoMemory)
            }
            result => result,
        }
    }

    /// The blocks `first..first + out.len()` of a content, `None` for zeros. `Ok(false)` if the disk does not have it.
    pub fn read(&self, blob: &BlobId, first: u64, out: &mut [Option<Page>]) -> ExofsResult<bool> {
        const TURNS: usize = 16;
        for _ in 0..TURNS {
            let Some((_, version)) = self.content(blob) else { return Ok(false) };
            let result = self.try_read(blob, first, out);
            if result == Err(ExofsError::ChecksumMismatch) && self.may_doubt() {
                // What is known of the disk here may be what is damaged.
                self.read_again()?;
                continue;
            }
            // Saved meanwhile: its blocks may already be those of somebody else.
            if self.content(blob).is_some_and(|(_, now)| now == version) {
                return result.map(|()| true);
            }
        }
        Err(ExofsError::IoError)
    }

    fn try_read(&self, blob: &BlobId, first: u64, out: &mut [Option<Page>]) -> ExofsResult<()> {
        let mut places = Vec::new();
        places.try_reserve_exact(out.len()).map_err(|_| ExofsError::NoMemory)?;
        while places.len() < out.len() {
            let index = first + places.len() as u64;
            let (place, is_table) = {
                let state = self.state.lock();
                let content = state.find(blob).ok_or(ExofsError::BlobNotFound)?;
                let is_table = has_tables(content.size);
                let at = if is_table { index / TABLE as u64 } else { index };
                (content.places.get(at as usize).copied().unwrap_or(Place::NOWHERE), is_table)
            };
            if is_table {
                let from = (index % TABLE as u64) as usize;
                let count = (TABLE - from).min(out.len() - places.len());
                places.extend_from_slice(&self.table(place)?[from..from + count]);
            } else {
                places.push(place);
            }
        }
        // Blocks that follow each other are read together.
        const MOST: usize = 64;
        let mut bytes = Vec::new();
        let mut done = 0;
        while done < places.len() {
            let start = places[done].block;
            if start == 0 {
                if places[done] != Place::NOWHERE {
                    return Err(ExofsError::ChecksumMismatch);
                }
                out[done] = None;
                done += 1;
                continue;
            }
            let count = places[done..].iter().zip(0..MOST as u64).take_while(|(place, i)| place.block == start + i).count();
            bytes.clear();
            bytes.try_reserve(count * BLOCK).map_err(|_| ExofsError::NoMemory)?;
            bytes.resize(count * BLOCK, 0);
            self.disk.read(start, &mut bytes)?;
            for (i, block) in bytes.as_chunks::<BLOCK>().0.iter().enumerate() {
                if sum(block) != places[done + i].sum {
                    return Err(ExofsError::ChecksumMismatch);
                }
                out[done + i] = Some(Page::with(None, 0, block)?);
            }
            done += count;
        }
        Ok(())
    }

    /// Reads all that the disk has again, if a fault of the kernel has stopped somebody in the middle of a change of what is
    /// here: the disk is never in the middle of one.
    pub fn read_again_if_cut(&self) -> ExofsResult<()> {
        if self.state.was_cut() { self.read_again() } else { Ok(()) }
    }

    /// Whether a block that is wrong is worth to read again all that the disk has: once a minute, as it may be the disk.
    fn may_doubt(&self) -> bool {
        const PAUSE_NS: u64 = 60_000_000_000;
        let now = machine_ns();
        let mut state = self.state.lock();
        let is_long_ago = state.doubted.is_none_or(|last| now.saturating_sub(last) > PAUSE_NS);
        if is_long_ago {
            state.doubted = Some(now);
        }
        is_long_ago
    }

    /// To be called before a save, or a checkpoint: the one before may have been given up anywhere.
    pub(super) fn is_whole(&self) -> ExofsResult<()> {
        let was_given_up = self.state.lock().is_saving;
        if was_given_up { self.read_again() } else { self.read_again_if_cut() }
    }

    /// As if a fault of the kernel had stopped somebody that was changing it.
    #[cfg(test)]
    pub fn cut(&self) {
        self.state.cut();
    }

    fn read_again(&self) -> ExofsResult<()> {
        let mut new = match super::load::load(&self.disk)? {
            Found::It(state) => state,
            Found::Unfinished | Found::Nothing => State::new(),
        };
        let mut state = self.state.lock();
        // Each content is another one than before, for those who remember its version.
        new.version += state.version;
        new.contents.values_mut().for_each(|content| content.version += state.version);
        new.turn = state.turn + 1;
        // Files of former versions that are open stay so.
        new.versions = state.versions.clone();
        new.doubted = state.doubted;
        // Half of the former one may be anything: it is not even taken apart.
        core::mem::forget(core::mem::replace(&mut *state, new));
        self.state.is_sound_again();
        Ok(())
    }

    // ── Saving ───────────────────────────────────────────────────────────────

    /// Makes all of `save` real in one step. If it fails, nothing of it is. One save at a time.
    pub fn save(&self, save: &Save) -> ExofsResult<()> {
        if save.changes.is_empty() && save.gone.is_empty() && save.rights.is_empty() {
            return Ok(());
        }
        match self.save_once(save) {
            // This is what is known of the disk here, that makes no sense: something has damaged it. The disk itself is right.
            Err(ExofsError::CorruptedStructure | ExofsError::InternalError) => {
                self.read_again()?;
                self.save_once(save)
            }
            result => result,
        }
    }

    fn save_once(&self, save: &Save) -> ExofsResult<()> {
        self.is_whole()?;
        if self.state.lock().root.is_none() {
            self.start_new_disk()?;
        }
        let (turn, view) = {
            let mut state = self.state.lock();
            state.is_saving = true;
            (state.turn, state.past.view())
        };
        let mut plan = Plan { turn, left: Left { view, ..Left::default() }, ..Plan::default() };
        let result = self.make(save, &mut plan).and_then(|()| self.write_records(&mut plan, save));
        let mut state = self.state.lock();
        // Read again meanwhile: what this save has taken is unknown there, and the disk may have it.
        state.is_saving = state.turn != turn;
        match result {
            Ok(()) => Ok(()),
            Err((error, _)) if state.turn != turn => Err(error),
            Err((error, is_known)) => {
                for run in plan.taken {
                    if is_known {
                        state.space.give(run)?;
                    } else {
                        // The disk may have this save: its blocks stay as they are until another one has replaced it.
                        state.leaving.push(run);
                    }
                }
                state.is_in_doubt |= !is_known;
                Err(error)
            }
        }
    }

    /// Writes the new blocks, that nothing refers to yet, and says what the records will be.
    fn make(&self, save: &Save, plan: &mut Plan) -> Result<(), (ExofsError, bool)> {
        self.make_blocks(save, plan).map_err(|error| (error, true))
    }

    fn make_blocks(&self, save: &Save, plan: &mut Plan) -> ExofsResult<()> {
        // How many blocks it needs. A table is written again if one of its blocks is, or if it loses some.
        let needed = {
            let state = self.state.lock();
            let (mut needed, mut for_files, mut is_a_file_larger) = (0, 0, false);
            for change in save.changes {
                if blocks_of(change.size) > self.disk.blocks() {
                    // Nobody asks for it (`blob_load::check_size`), and `load.rs` would refuse the whole disk.
                    return Err(ExofsError::NoSpace);
                }
                let old = state.contents.get(&change.blob);
                let blocks = change.blocks.iter().filter(|(_, page)| page.is_some()).count() + pieces_to_write(old, change)?.len();
                needed += blocks as u64;
                if change.is_file {
                    for_files += blocks as u64;
                    is_a_file_larger |= blocks_of(change.size) > old.map_or(0, |old| blocks_of(old.size));
                }
            }
            if is_a_file_larger {
                let more = save.changes.iter().map(|change| 51 + 16 * places_of(change.size)).sum::<u64>() + save.rights.len() as u64 * RIGHTS_SIZE;
                if state.space.free() < for_files + reserve(&state, more) {
                    return Err(state.space.is_full());
                }
            }
            needed
        };
        let near = save.changes.first().and_then(|change| {
            let first = change.blocks.first()?.0.checked_sub(1)?;
            self.place_of(&change.blob, first).ok()
        });
        plan.taken = self.state.lock().space.take(needed, near.map_or(0, |place| place.block + 1))?;

        let runs = plan.taken.clone();
        let mut free = Giver(runs.iter(), Run { start: 0, count: 0 });
        let mut writer = Writer::new(&self.disk);
        let born = plan.left.view.last;
        for change in save.changes {
            let mut places = Vec::new();
            places.try_reserve_exact(change.blocks.len()).map_err(|_| ExofsError::NoMemory)?;
            for (index, page) in &change.blocks {
                let place = match page {
                    Some(page) => {
                        let place = Place { block: free.next()?, sum: sum(&page[..]), born };
                        writer.write(place.block, page)?;
                        place
                    }
                    None => Place::NOWHERE,
                };
                places.push((*index, place));
            }
            self.change_places(change, &places, plan, &mut free, &mut writer)?;
        }
        for blob in save.gone {
            let Some(old) = self.state.lock().contents.get(blob).cloned() else { continue };
            self.leave_all(&old, 0, &mut plan.left)?;
            plan.records.push(Record::Gone(*blob));
        }
        writer.end()
    }

    /// Where one block is.
    fn place_of(&self, blob: &BlobId, index: u64) -> ExofsResult<Place> {
        let content = self.state.lock().contents.get(blob).map(|content| {
            let at = if has_tables(content.size) { index / TABLE as u64 } else { index };
            (has_tables(content.size), content.places.get(at as usize).copied().unwrap_or(Place::NOWHERE))
        });
        match content {
            Some((true, table)) => Ok(self.table(table)?[(index % TABLE as u64) as usize]),
            Some((false, place)) => Ok(place),
            None => Err(ExofsError::BlobNotFound),
        }
    }

    /// Leaves the blocks of a content from the place `from` of its record on.
    fn leave_all(&self, content: &Content, from: usize, left: &mut Left) -> ExofsResult<()> {
        for &place in content.places.iter().skip(from) {
            if has_tables(content.size) && place != Place::NOWHERE {
                self.table_to_change(place)?.iter().try_for_each(|&place| left.add(place))?;
            }
            left.add(place)?;
        }
        Ok(())
    }

    /// The new places of a content: those of `written`, and the others as they were.
    fn change_places(&self, change: &Change, written: &[(u64, Place)], plan: &mut Plan, free: &mut Giver, writer: &mut Writer) -> ExofsResult<()> {
        let old = self.state.lock().contents.get(&change.blob).cloned().unwrap_or_default();
        let (had_tables, has) = (has_tables(old.size), has_tables(change.size));
        let count = places_of(change.size) as usize;
        let since = plan.left.view.last;
        let mut new = Content { size: change.size, places: Vec::new(), version: 0, since };
        new.places.try_reserve_exact(count).map_err(|_| ExofsError::NoMemory)?;
        let mut changed: Vec<u32> = Vec::new();
        if !has {
            // All its places are in the record.
            let kept = change.kept.min(count as u64) as usize;
            let table = if had_tables { Some(self.table_to_change(old.places[0])?) } else { None };
            let before = |i: usize| table.as_ref().map_or_else(|| old.places.get(i).copied().unwrap_or_default(), |table| table[i]);
            new.places.extend((0..kept).map(before));
            new.places.resize(count, Place::NOWHERE);
            for &(index, place) in written {
                plan.left.add(core::mem::replace(&mut new.places[index as usize], place))?;
            }
            match table {
                Some(table) => {
                    table[kept..].iter().try_for_each(|&place| plan.left.add(place))?;
                    plan.left.add(old.places[0])?;
                    self.leave_all(&old, 1, &mut plan.left)?;
                }
                None => old.places.iter().skip(kept).try_for_each(|&place| plan.left.add(place))?,
            }
            changed.extend(0..count as u32);
        } else {
            // Tables of which nothing is kept are not even read again.
            let kept = change.kept.min(blocks_of(change.size));
            let kept_tables = kept.div_ceil(TABLE as u64) as usize;
            new.places.extend(old.places.iter().copied().filter(|_| had_tables).take(kept_tables));
            new.places.resize(count, Place::NOWHERE);
            let mut written = written.iter().peekable();
            for piece in pieces_to_write(Some(&old), change)? {
                let first = piece as u64 * TABLE as u64;
                let mut table = if had_tables {
                    *self.table_to_change(new.places[piece])?
                } else if piece == 0 {
                    core::array::from_fn(|i| old.places.get(i).copied().unwrap_or_default())
                } else {
                    [Place::NOWHERE; TABLE]
                };
                // What is past what is kept, or past the end.
                for place in table.iter_mut().skip(kept.saturating_sub(first).min(TABLE as u64) as usize) {
                    plan.left.add(core::mem::take(place))?;
                }
                while let Some((index, place)) = written.next_if(|(index, _)| *index < first + TABLE as u64) {
                    plan.left.add(core::mem::replace(&mut table[(index - first) as usize], *place))?;
                }
                plan.left.add(new.places[piece])?;
                let bytes = write_table(&table);
                let bytes: &Bytes = bytes[..].try_into().map_err(|_| ExofsError::InternalError)?;
                new.places[piece] = Place { block: free.next()?, sum: sum(bytes), born: since };
                writer.write(new.places[piece].block, bytes)?;
                plan.tables.push((new.places[piece].block, Arc::try_new(table).map_err(|_| ExofsError::NoMemory)?));
                changed.push(piece as u32);
            }
            if had_tables {
                self.leave_all(&old, kept_tables, &mut plan.left)?;
                // A table that is gone has no place any more, and the record has to say it.
                for piece in kept_tables..old.places.len().min(count) {
                    if !changed.contains(&(piece as u32)) {
                        changed.push(piece as u32);
                    }
                }
                changed.sort_unstable();
            }
        }
        // A record says all the places, or only those that have changed. More than one if they are many.
        let is_whole = !had_tables || !has;
        let mut parts = changed.chunks(PLACES_AT_ONCE);
        let mut is_first = true;
        loop {
            let part = parts.next();
            if part.is_none() && !is_first {
                break;
            }
            let places = part.unwrap_or_default().iter().map(|&i| (i, new.places[i as usize])).collect();
            plan.records.push(Record::Content { blob: change.blob, since, size: change.size, is_whole: is_whole && is_first, places });
            is_first = false;
        }
        plan.contents.push((change.blob, new));
        Ok(())
    }

    /// The step that makes the save real: its records in the log, or a whole checkpoint if they do not fit there.
    fn write_records(&self, plan: &mut Plan, save: &Save) -> Result<(), (ExofsError, bool)> {
        let known = |error| (error, true);
        for (blob, rights) in save.rights {
            plan.records.push(rights.map_or(Record::NoRights(*blob), |rights| Record::Rights(*blob, plan.left.view.last, rights)));
        }
        plan.records.extend(plan.taken.iter().copied().map(Record::Taken));
        plan.records.extend(plan.left.free.iter().copied().map(Record::Free));
        plan.records.extend(plan.left.records());
        let (clock, must_look) = {
            let state = self.state.lock();
            (state.clock_now(), state.must_look)
        };
        plan.records.push(Record::Clock(clock));
        plan.records.extend(must_look.then_some(Record::Look));
        let mut batch = new_batch();
        batch.try_reserve(plan.records.iter().map(Record::size).sum::<usize>()).map_err(|_| known(ExofsError::NoMemory))?;
        plan.records.iter().for_each(|record| record.write(&mut batch));

        if !self.write_log(batch, plan.turn)? {
            return self.checkpoint_with(Some((plan, save)));
        }
        let unknown = |error| (error, false);
        let mut state = self.state.lock();
        Self::publish(&mut state, plan, save);
        for run in core::mem::take(&mut plan.left.free) {
            state.space.give(run).map_err(unknown)?;
        }
        Ok(())
    }

    /// Adds a group of records to the log: they are real once it returns `true`. `false`: there is no room for them. `turn`:
    /// that of the state that they were made for.
    pub(super) fn write_log(&self, mut batch: Vec<u8>, turn: u64) -> Result<bool, (ExofsError, bool)> {
        let known = |error| (error, true);
        let (log, at, sequence, fits) = {
            let state = self.state.lock();
            if state.turn != turn {
                return Err(known(ExofsError::IoError));
            }
            let root = state.root.as_ref().ok_or(known(ExofsError::InternalError))?;
            let room = root.log[0].count;
            let used = (state.log_at + room - root.log_at) % room;
            let blocks = batch.len().div_ceil(BLOCK) as u64;
            (root.log, state.log_at, state.sequence, !state.is_in_doubt && used + blocks < room)
        };
        if !fits {
            return Ok(false);
        }
        seal_log(&mut batch, sequence).map_err(known)?;
        // What the records refer to is on the disk before them.
        self.disk.flush().map_err(known)?;
        let unknown = |error| (error, false);
        for room in log {
            let first = (batch.len() / BLOCK).min((room.count - at) as usize) * BLOCK;
            self.disk.write(room.start + at, &batch[..first]).map_err(unknown)?;
            self.disk.write(room.start, &batch[first..]).map_err(unknown)?;
        }
        self.disk.flush().map_err(unknown)?;

        let mut state = self.state.lock();
        if state.turn != turn {
            return Err(unknown(ExofsError::IoError));
        }
        state.sequence += 1;
        state.log_at = (at + (batch.len() / BLOCK) as u64) % log[0].count;
        Ok(true)
    }

    pub(super) fn publish(state: &mut State, plan: &mut Plan, save: &Save) {
        for (blob, content) in plan.contents.drain(..) {
            state.put(blob, content);
        }
        save.gone.iter().for_each(|blob| state.remove(blob));
        let last = plan.left.view.last;
        save.rights.iter().for_each(|(blob, rights)| state.put_rights(*blob, rights.map(|rights| (last, rights))));
        for (born, runs) in core::mem::take(&mut plan.left.kept) {
            runs.into_iter().for_each(|run| state.past.put_blocks(born, last, run));
        }
        plan.tables.drain(..).for_each(|(block, table)| state.tables.keep(block, table));
        plan.taken.clear();
    }

    // ── A new disk ───────────────────────────────────────────────────────────

    /// The first root is there. Nothing to write if the disk has all that it needs.
    fn end_new_disk(&self) -> ExofsResult<()> {
        let Some(root) = self.state.lock().root.clone() else { return Ok(()) };
        super::load::fill_places(&self.disk, &root)?;
        super::load::write_marks(&self.disk, &root.secret, true)
    }

    fn start_new_disk(&self) -> ExofsResult<()> {
        let (root, space) = super::load::new_disk(&self.disk)?;
        let secret = root.secret;
        super::load::write_marks(&self.disk, &secret, false)?;
        {
            let mut state = self.state.lock();
            state.space = space;
            state.root = Some(root);
        }
        let result = self.checkpoint_with(None).map_err(|(error, _)| error).and_then(|()| self.end_new_disk());
        result.inspect_err(|_| {
            // Not a store yet: the next save starts again.
            let mut state = self.state.lock();
            (state.root, state.space, state.is_in_doubt) = (None, Space::new(), false);
            state.leaving.clear();
        })
    }
}

/// The tables of a content that a change writes again, by their number and in order. None if it has no tables any more.
fn pieces_to_write(old: Option<&Content>, change: &Change) -> ExofsResult<Vec<usize>> {
    let mut pieces = Vec::new();
    if !has_tables(change.size) {
        return Ok(pieces);
    }
    let old_size = old.map_or(0, |old| old.size);
    pieces.try_reserve(change.blocks.len() + 2).map_err(|_| ExofsError::NoMemory)?;
    // The first one is new if its places were in the record, and the last one loses what is past the end.
    if old_size != 0 && !has_tables(old_size) {
        pieces.push(0);
    }
    for (index, _) in &change.blocks {
        let piece = (index / TABLE as u64) as usize;
        if pieces.last() != Some(&piece) {
            pieces.push(piece);
        }
    }
    let last = places_of(change.size) as usize - 1;
    if blocks_of(change.size) < blocks_of(old_size) && pieces.last() != Some(&last) {
        pieces.push(last);
    }
    // One that loses some of its blocks in the middle.
    if change.kept < blocks_of(change.size).min(blocks_of(old_size)) {
        let cut = (change.kept / TABLE as u64) as usize;
        if let Err(at) = pieces.binary_search(&cut) {
            pieces.insert(at, cut);
        }
    }
    Ok(pieces)
}

/// The block number `index` of these runs.
pub(super) fn nth(runs: &[Run], mut index: u64) -> Option<u64> {
    runs.iter().find_map(|run| {
        let found = (index < run.count).then(|| run.start + index);
        index = index.wrapping_sub(run.count);
        found
    })
}
