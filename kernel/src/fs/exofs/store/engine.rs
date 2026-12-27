//! What the store knows, and what a save does to it.

use alloc::collections::BTreeMap;
use alloc::sync::Arc;
use alloc::vec::Vec;

use super::disk::{Disk, Writer};
use super::format::{self, new_batch, read_table, seal_checkpoint, seal_log, sum, write_table, Bytes, Place, Record, Root, Run, BATCH, BLOCK, PLACES_AT_ONCE, TABLE};
use super::page::Page;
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
struct Tables {
    known: BTreeMap<u64, Table>,
    /// The next one to leave is after this one.
    hand: u64,
}

impl Tables {
    const MOST: usize = 1024;

    fn keep(&mut self, block: u64, table: Table) {
        while self.known.len() >= Self::MOST {
            let next = self.known.range(self.hand..).next().or_else(|| self.known.first_key_value()).map(|(&block, _)| block);
            let Some(next) = next else { break };
            self.known.remove(&next);
            self.hand = next + 1;
        }
        self.known.insert(block, table);
    }
}

pub(super) struct State {
    /// `None`: nothing was ever saved on this disk.
    pub root: Option<Root>,
    pub contents: BTreeMap<BlobId, Content>,
    pub rights: BTreeMap<BlobId, Attributes>,
    pub space: Space,
    /// Free once the next save is there to stay: the disk may still refer to them, since a save has failed.
    pub leaving: Vec<Run>,
    /// The next save: its number, and where it goes in the log.
    pub sequence: u64,
    pub log_at: u64,
    /// A save has failed half-way: nobody knows which root or which end of the log the disk has.
    pub is_in_doubt: bool,
    /// Bytes of all the records of the contents and of their rights.
    pub records: u64,
    pub version: u64,
    /// Blocks of the checkpoint, or ends of the log, of which neither copy was good.
    pub damaged: u64,
    tables: Tables,
}

impl State {
    pub fn new() -> Self {
        Self {
            root: None, contents: BTreeMap::new(), rights: BTreeMap::new(), space: Space::new(), leaving: Vec::new(), sequence: 1, log_at: 0,
            is_in_doubt: false, records: 0, version: 0, damaged: 0, tables: Tables::default(),
        }
    }

    pub fn put(&mut self, blob: BlobId, mut content: Content) {
        self.version += 1;
        content.version = self.version;
        self.records += record_size(&content);
        if let Some(old) = self.contents.insert(blob, content) {
            self.records -= record_size(&old);
        }
    }

    pub fn put_rights(&mut self, blob: BlobId, rights: Option<Attributes>) {
        let had = match rights {
            Some(rights) => {
                self.records += RIGHTS_SIZE;
                self.rights.insert(blob, rights)
            }
            None => self.rights.remove(&blob),
        };
        self.records -= had.map_or(0, |_| RIGHTS_SIZE);
    }

    pub fn remove(&mut self, blob: &BlobId) {
        if let Some(old) = self.contents.remove(blob) {
            self.records -= record_size(&old);
        }
    }

    /// Blocks of one copy of a checkpoint that has this and `more` bytes of records, with some room for what its own blocks
    /// change.
    fn checkpoint_blocks(&self, more: u64) -> u64 {
        const FREE_SIZE: u64 = 17;
        let runs = (self.space.pieces() + 4 * format::PIECES + self.leaving.len()) as u64;
        // A block may end before a record that does not fit: a quarter at most stays empty.
        let bytes = self.records + more + runs * FREE_SIZE;
        bytes.div_ceil((BLOCK - BATCH) as u64 * 3 / 4) + 1
    }
}

const RIGHTS_SIZE: u64 = 1 + super::format::RIGHTS_RECORD as u64;

fn record_size(content: &Content) -> u64 {
    let places = content.places.len() as u64;
    47 * (places / PLACES_AT_ONCE as u64 + 1) + 16 * places
}

/// A content as a save finds it: its new size, and its blocks that are not those of the disk.
pub struct Change {
    pub blob: BlobId,
    pub size: u64,
    /// Number of the block and its bytes, `None` for zeros. In order, and all of them inside of the size.
    pub blocks: Vec<(u64, Option<Page>)>,
}

/// All that becomes real together.
#[derive(Default)]
pub struct Save<'a> {
    pub changes: &'a [Change],
    pub gone: &'a [BlobId],
    /// New rights of files, `None`: they have none any more.
    pub rights: &'a [(BlobId, Option<Attributes>)],
    /// Refused if it would take the last blocks, that the lists of names and the checkpoints need.
    pub is_for_files: bool,
}

pub struct Store {
    pub(super) disk: Disk,
    pub(super) state: SpinLock<State>,
}

/// The state of the disk once a save is done, before it is.
#[derive(Default)]
struct Plan {
    contents: Vec<(BlobId, Content)>,
    taken: Vec<Run>,
    left: Vec<Run>,
    tables: Vec<(u64, Table)>,
    records: Vec<Record>,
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

/// Adds a block to those that a save leaves.
fn leave(left: &mut Vec<Run>, block: u64) -> ExofsResult<()> {
    match left.last_mut() {
        _ if block == 0 => {}
        Some(last) if last.end() == block => last.count += 1,
        _ => {
            left.try_reserve(1).map_err(|_| ExofsError::NoMemory)?;
            left.push(Run { start: block, count: 1 });
        }
    }
    Ok(())
}

impl Store {
    /// The store of a disk: what it has, or nothing if it is new.
    pub fn open(device: Arc<dyn BlockDevice>) -> ExofsResult<Self> {
        let disk = Disk::new(device)?;
        let state = super::load::load(&disk)?;
        Ok(Self { disk, state: SpinLock::new(state) })
    }

    // ── Reading ──────────────────────────────────────────────────────────────

    /// Size of a content, and a number that changes each time it is saved.
    pub fn content(&self, blob: &BlobId) -> Option<(u64, u64)> {
        self.state.lock().contents.get(blob).map(|content| (content.size, content.version))
    }

    pub(super) fn table(&self, place: Place) -> ExofsResult<Table> {
        if place == Place::NOWHERE {
            return Arc::try_new([Place::NOWHERE; TABLE]).map_err(|_| ExofsError::NoMemory);
        }
        if let Some(table) = self.state.lock().tables.known.get(&place.block) {
            return Ok(table.clone());
        }
        let bytes = self.disk.read_one(place.block)?;
        if sum(&bytes[..]) != place.sum {
            return Err(ExofsError::ChecksumMismatch);
        }
        let table = Arc::try_new(read_table(&bytes)).map_err(|_| ExofsError::NoMemory)?;
        self.state.lock().tables.keep(place.block, table.clone());
        Ok(table)
    }

    /// The blocks `first..first + out.len()` of a content, `None` for zeros. `Ok(false)` if the disk does not have it.
    pub fn read(&self, blob: &BlobId, first: u64, out: &mut [Option<Page>]) -> ExofsResult<bool> {
        const TURNS: usize = 16;
        for _ in 0..TURNS {
            let Some((_, version)) = self.content(blob) else { return Ok(false) };
            let result = self.try_read(blob, first, out);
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
                let content = state.contents.get(blob).ok_or(ExofsError::BlobNotFound)?;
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

    // ── Saving ───────────────────────────────────────────────────────────────

    /// Makes all of `save` real in one step. If it fails, nothing of it is. One save at a time.
    pub fn save(&self, save: &Save) -> ExofsResult<()> {
        if save.changes.is_empty() && save.gone.is_empty() && save.rights.is_empty() {
            return Ok(());
        }
        if self.state.lock().root.is_none() {
            self.start_new_disk()?;
        }
        let mut plan = Plan::default();
        let result = self.make(save, &mut plan).and_then(|()| self.write_records(&mut plan, save));
        match result {
            Ok(()) => Ok(()),
            Err((error, is_known)) => {
                let mut state = self.state.lock();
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
            let mut needed = 0;
            for change in save.changes {
                let old = state.contents.get(&change.blob);
                needed += change.blocks.iter().filter(|(_, page)| page.is_some()).count() as u64;
                needed += pieces_to_write(old, change)?.len() as u64;
            }
            if save.is_for_files {
                let more = save.changes.iter().map(|change| 47 + 16 * places_of(change.size)).sum::<u64>() + save.rights.len() as u64 * RIGHTS_SIZE;
                let reserve = reserve(&state, more);
                let grows = save.changes.iter().any(|change| {
                    let old = state.contents.get(&change.blob);
                    blocks_of(change.size) > old.map_or(0, |old| blocks_of(old.size))
                });
                if grows && state.space.free() < needed + reserve {
                    return Err(ExofsError::NoSpace);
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
        for change in save.changes {
            let mut places = Vec::new();
            places.try_reserve_exact(change.blocks.len()).map_err(|_| ExofsError::NoMemory)?;
            for (index, page) in &change.blocks {
                let place = match page {
                    Some(page) => {
                        let place = Place { block: free.next()?, sum: sum(&page[..]) };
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
    pub(super) fn leave_all(&self, content: &Content, from: usize, left: &mut Vec<Run>) -> ExofsResult<()> {
        for &place in content.places.iter().skip(from) {
            if has_tables(content.size) && place != Place::NOWHERE {
                self.table(place)?.iter().try_for_each(|place| leave(left, place.block))?;
            }
            leave(left, place.block)?;
        }
        Ok(())
    }

    /// The new places of a content: those of `written`, and the others as they were.
    fn change_places(&self, change: &Change, written: &[(u64, Place)], plan: &mut Plan, free: &mut Giver, writer: &mut Writer) -> ExofsResult<()> {
        let old = self.state.lock().contents.get(&change.blob).cloned().unwrap_or_default();
        let (had_tables, has) = (has_tables(old.size), has_tables(change.size));
        let count = places_of(change.size) as usize;
        let mut new = Content { size: change.size, places: Vec::new(), version: 0 };
        new.places.try_reserve_exact(count).map_err(|_| ExofsError::NoMemory)?;
        let mut changed: Vec<u32> = Vec::new();
        if !has {
            // All its places are in the record.
            let table = if had_tables { Some(self.table(old.places[0])?) } else { None };
            let before = |i: usize| table.as_ref().map_or_else(|| old.places.get(i).copied().unwrap_or_default(), |table| table[i]);
            new.places.extend((0..count).map(before));
            for &(index, place) in written {
                leave(&mut plan.left, core::mem::replace(&mut new.places[index as usize], place).block)?;
            }
            match table {
                Some(table) => {
                    table[count..].iter().try_for_each(|place| leave(&mut plan.left, place.block))?;
                    leave(&mut plan.left, old.places[0].block)?;
                    self.leave_all(&old, 1, &mut plan.left)?;
                }
                None => old.places.iter().skip(count).try_for_each(|place| leave(&mut plan.left, place.block))?,
            }
            changed.extend(0..count as u32);
        } else {
            new.places.extend(old.places.iter().copied().filter(|_| had_tables).take(count));
            new.places.resize(count, Place::NOWHERE);
            let mut written = written.iter().peekable();
            for piece in pieces_to_write(Some(&old), change)? {
                let first = piece as u64 * TABLE as u64;
                let mut table = if had_tables {
                    *self.table(new.places[piece])?
                } else if piece == 0 {
                    core::array::from_fn(|i| old.places.get(i).copied().unwrap_or_default())
                } else {
                    [Place::NOWHERE; TABLE]
                };
                while let Some((index, place)) = written.next_if(|(index, _)| *index < first + TABLE as u64) {
                    leave(&mut plan.left, core::mem::replace(&mut table[(index - first) as usize], *place).block)?;
                }
                // What is past the end.
                for place in table.iter_mut().skip((blocks_of(change.size) - first).min(TABLE as u64) as usize) {
                    leave(&mut plan.left, core::mem::take(place).block)?;
                }
                leave(&mut plan.left, new.places[piece].block)?;
                let bytes = write_table(&table);
                let bytes: &Bytes = bytes[..].try_into().map_err(|_| ExofsError::InternalError)?;
                new.places[piece] = Place { block: free.next()?, sum: sum(bytes) };
                writer.write(new.places[piece].block, bytes)?;
                plan.tables.push((new.places[piece].block, Arc::try_new(table).map_err(|_| ExofsError::NoMemory)?));
                changed.push(piece as u32);
            }
            if had_tables {
                self.leave_all(&old, count, &mut plan.left)?;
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
            plan.records.push(Record::Content { blob: change.blob, size: change.size, is_whole: is_whole && is_first, places });
            is_first = false;
        }
        plan.contents.push((change.blob, new));
        Ok(())
    }

    /// The step that makes the save real: its records in the log, or a whole checkpoint if they do not fit there.
    fn write_records(&self, plan: &mut Plan, save: &Save) -> Result<(), (ExofsError, bool)> {
        let known = |error| (error, true);
        for (blob, rights) in save.rights {
            plan.records.push(rights.map_or(Record::NoRights(*blob), |rights| Record::Rights(*blob, rights)));
        }
        plan.records.extend(plan.taken.iter().copied().map(Record::Taken));
        plan.records.extend(plan.left.iter().copied().map(Record::Free));
        let mut batch = new_batch();
        batch.try_reserve(plan.records.iter().map(Record::size).sum::<usize>()).map_err(|_| known(ExofsError::NoMemory))?;
        plan.records.iter().for_each(|record| record.write(&mut batch));

        let (log, at, sequence, fits) = {
            let state = self.state.lock();
            let root = state.root.as_ref().ok_or(known(ExofsError::InternalError))?;
            let room = root.log[0].count;
            let used = (state.log_at + room - root.log_at) % room;
            let blocks = batch.len().div_ceil(BLOCK) as u64;
            (root.log, state.log_at, state.sequence, !state.is_in_doubt && used + blocks < room)
        };
        if !fits {
            return self.checkpoint_with(Some((plan, save)));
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
        state.sequence += 1;
        state.log_at = (at + (batch.len() / BLOCK) as u64) % log[0].count;
        Self::publish(&mut state, plan, save);
        for run in core::mem::take(&mut plan.left) {
            state.space.give(run).map_err(unknown)?;
        }
        Ok(())
    }

    fn publish(state: &mut State, plan: &mut Plan, save: &Save) {
        for (blob, content) in plan.contents.drain(..) {
            state.put(blob, content);
        }
        save.gone.iter().for_each(|blob| state.remove(blob));
        save.rights.iter().for_each(|(blob, rights)| state.put_rights(*blob, *rights));
        plan.tables.drain(..).for_each(|(block, table)| state.tables.keep(block, table));
        plan.taken.clear();
    }

    // ── Checkpoints ──────────────────────────────────────────────────────────

    /// Writes a checkpoint if the log is more than half full. For the thread that saves now and then: whoever saves later will
    /// not have to.
    pub fn tidy(&self) -> ExofsResult<()> {
        let is_long = {
            let state = self.state.lock();
            state.root.as_ref().is_some_and(|root| 2 * ((state.log_at + root.log[0].count - root.log_at) % root.log[0].count) > root.log[0].count)
        };
        if is_long { self.checkpoint_with(None).map_err(|(error, _)| error) } else { Ok(()) }
    }

    /// Writes all that the store knows, with the changes of a save if there is one, then the root that makes it real.
    fn checkpoint_with(&self, mut save: Option<(&mut Plan, &Save)>) -> Result<(), (ExofsError, bool)> {
        let known = |error| (error, true);
        let mut state = self.state.lock();
        let more = save.as_ref().map_or(0, |(plan, _)| plan.records.iter().map(Record::size).sum::<usize>() as u64);
        let old = state.root.clone().ok_or(known(ExofsError::InternalError))?;
        let blocks = state.checkpoint_blocks(more);
        let mut copies: [Vec<Run>; 2] = [Vec::new(), Vec::new()];
        for i in 0..2 {
            // One at each end, as far as possible: a scratch does not take both.
            match state.space.take(blocks, if i == 0 { 0 } else { self.disk.blocks() / 2 }) {
                Ok(runs) if runs.len() <= format::PIECES => copies[i] = runs,
                // None, or in too many pieces for the root.
                result => {
                    let error = result.as_ref().err().copied().unwrap_or(ExofsError::NoSpace);
                    copies.iter().chain(&result).flatten().try_for_each(|&run| state.space.give(run)).map_err(known)?;
                    return Err(known(error));
                }
            }
        }
        // What will be free once this checkpoint is the one that counts.
        let mut after = state.space.clone();
        let left = save.as_ref().map(|(plan, _)| &plan.left[..]).unwrap_or_default();
        let freed = left.iter().chain(&state.leaving).chain(old.checkpoint.iter().flatten());
        freed.copied().try_for_each(|run| after.give(run)).map_err(known)?;
        let root = Root {
            generation: old.generation + 1,
            blocks: self.disk.blocks(),
            log: old.log,
            // Not the number of a save that has failed: what it may have left in the log is not the next one.
            sequence: state.sequence + 1,
            log_at: state.log_at,
            checkpoint_blocks: blocks,
            checkpoint: copies,
        };
        let changes = save.as_ref().map(|(plan, save)| Changes::of(plan, save));
        drop(state);

        let result = self.write_checkpoint(&root, changes.as_ref(), &after);
        let mut state = self.state.lock();
        if let Err((error, is_known)) = result {
            for &run in root.checkpoint.iter().flatten() {
                if is_known {
                    state.space.give(run).map_err(known)?;
                } else {
                    state.leaving.push(run);
                }
            }
            // Its number is taken: the disk may have it.
            if let Some(own) = state.root.as_mut().filter(|_| !is_known) {
                own.generation += 1;
            }
            state.is_in_doubt |= !is_known;
            return Err((error, is_known));
        }
        state.sequence = root.sequence;
        state.root = Some(root);
        state.space = after;
        state.leaving.clear();
        state.is_in_doubt = false;
        if let Some((plan, save)) = &mut save {
            Self::publish(&mut state, plan, save);
            plan.left.clear();
        }
        Ok(())
    }

    fn write_checkpoint(&self, root: &Root, changes: Option<&Changes>, space: &Space) -> Result<(), (ExofsError, bool)> {
        self.write_everything(root, changes, space).map_err(|error| (error, true))?;
        // From here on, the disk may have it.
        let place = super::load::root_place(root.generation);
        let bytes = root.write().map_err(|error| (error, true))?;
        let write = || {
            place.iter().try_for_each(|&block| self.disk.write(block, &bytes))?;
            self.disk.flush()
        };
        write().map_err(|error| (error, false))
    }

    /// Both copies of a checkpoint. Only one save at a time changes the store: it is the same from the first record to the last.
    fn write_everything(&self, root: &Root, changes: Option<&Changes>, space: &Space) -> ExofsResult<()> {
        let mut out = CheckpointWriter { root, copies: [Writer::new(&self.disk), Writer::new(&self.disk)], batch: new_batch(), index: 0 };
        // A few at a time: the others read the disk meanwhile.
        const AT_ONCE: usize = 64;
        let mut next = Some(BlobId::ZERO);
        while let Some(from) = next.take() {
            let some: Vec<(BlobId, Content)> = {
                let state = self.state.lock();
                let mut some = state.contents.range(from..).take(AT_ONCE + 1).map(|(blob, content)| (*blob, content.clone())).collect::<Vec<_>>();
                if some.len() > AT_ONCE {
                    next = some.pop().map(|(blob, _)| blob);
                }
                some
            };
            for (blob, content) in some.iter().filter(|(blob, _)| changes.is_none_or(|changes| !changes.contents.contains_key(blob))) {
                out.content(blob, content)?;
            }
        }
        for (blob, content) in changes.iter().flat_map(|changes| &changes.contents) {
            content.map_or(Ok(()), |content| out.content(blob, content))?;
        }
        let mut next = Some(BlobId::ZERO);
        while let Some(from) = next.take() {
            let mut some: Vec<(BlobId, Attributes)> = self.state.lock().rights.range(from..).take(AT_ONCE + 1).map(|(blob, rights)| (*blob, *rights)).collect();
            if some.len() > AT_ONCE {
                next = some.pop().map(|(blob, _)| blob);
            }
            for (blob, rights) in some.iter().filter(|(blob, _)| changes.is_none_or(|changes| !changes.rights.contains_key(blob))) {
                out.record(&Record::Rights(*blob, *rights))?;
            }
        }
        for (blob, rights) in changes.iter().flat_map(|changes| &changes.rights) {
            rights.map_or(Ok(()), |rights| out.record(&Record::Rights(*blob, rights)))?;
        }
        space.runs().try_for_each(|run| out.record(&Record::Free(run)))?;
        out.end()?;
        self.disk.flush()
    }

    // ── A new disk ───────────────────────────────────────────────────────────

    fn start_new_disk(&self) -> ExofsResult<()> {
        let mut state = self.state.lock();
        let (root, space) = super::load::new_disk(&self.disk)?;
        state.space = space;
        state.root = Some(root);
        drop(state);
        self.checkpoint_with(None).map_err(|(error, _)| {
            // Not a store yet: the next save starts again.
            let mut state = self.state.lock();
            (state.root, state.space, state.is_in_doubt) = (None, Space::new(), false);
            state.leaving.clear();
            error
        })
    }
}

/// Blocks that files leave, for a disk as it is and `more` bytes of records: two checkpoints, and some lists of names.
pub(super) fn reserve(state: &State, more: u64) -> u64 {
    const LISTS: u64 = 16;
    2 * state.checkpoint_blocks(more) + LISTS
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
    Ok(pieces)
}

/// A save by the names of what it changes, for a checkpoint.
struct Changes<'a> {
    contents: BTreeMap<BlobId, Option<&'a Content>>,
    rights: BTreeMap<BlobId, Option<Attributes>>,
}

impl<'a> Changes<'a> {
    fn of(plan: &'a Plan, save: &Save) -> Self {
        let gone = save.gone.iter().map(|blob| (*blob, None));
        let contents = plan.contents.iter().map(|(blob, content)| (*blob, Some(content))).chain(gone).collect();
        Self { contents, rights: save.rights.iter().copied().collect() }
    }
}

struct CheckpointWriter<'a> {
    root: &'a Root,
    copies: [Writer<'a>; 2],
    batch: Vec<u8>,
    index: u64,
}

impl CheckpointWriter<'_> {
    fn content(&mut self, blob: &BlobId, content: &Content) -> ExofsResult<()> {
        let mut is_first = true;
        let mut places = (0..).zip(content.places.iter().copied()).filter(|(_, place)| *place != Place::NOWHERE).peekable();
        while is_first || places.peek().is_some() {
            let some = places.by_ref().take(PLACES_AT_ONCE).collect();
            self.record(&Record::Content { blob: *blob, size: content.size, is_whole: is_first, places: some })?;
            is_first = false;
        }
        Ok(())
    }

    fn record(&mut self, record: &Record) -> ExofsResult<()> {
        if self.batch.len() + record.size() > BLOCK {
            self.block()?;
        }
        record.write(&mut self.batch);
        Ok(())
    }

    /// Writes the block that is full, in both copies.
    fn block(&mut self) -> ExofsResult<()> {
        if self.index >= self.root.checkpoint_blocks {
            return Err(ExofsError::InternalError);
        }
        seal_checkpoint(&mut self.batch, self.root.generation, self.index)?;
        let bytes = self.batch[..].try_into().map_err(|_| ExofsError::InternalError)?;
        for (runs, copy) in self.root.checkpoint.iter().zip(&mut self.copies) {
            copy.write(nth(runs, self.index).ok_or(ExofsError::InternalError)?, bytes)?;
        }
        self.index += 1;
        self.batch = new_batch();
        Ok(())
    }

    /// Blocks that are not needed say so: none is left as it was.
    fn end(&mut self) -> ExofsResult<()> {
        while self.index < self.root.checkpoint_blocks {
            self.block()?;
        }
        self.copies.iter_mut().try_for_each(Writer::end)
    }
}

/// The block number `index` of these runs.
pub(super) fn nth(runs: &[Run], mut index: u64) -> Option<u64> {
    runs.iter().find_map(|run| {
        let found = (index < run.count).then(|| run.start + index);
        index = index.wrapping_sub(run.count);
        found
    })
}
