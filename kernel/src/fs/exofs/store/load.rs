//! What a disk has when the machine starts: the last checkpoint, then the saves that came after it.

use alloc::vec::Vec;

use super::disk::Disk;
use super::engine::{blocks_of, has_tables, nth, places_of, Content, State};
use super::format::{self, is_log, log_blocks, open_checkpoint, open_log, read_table, sum, Bytes, Place, Record, Root, Run, Secret, BLOCK, PLACES_AT_ONCE};
use super::space::Space;
use crate::fs::exofs::core::{BlobId, ExofsError, ExofsResult};

/// Two places for each root, and eight roots before the first place is used again.
const ROOTS: [u64; 2] = [8, 16];
const TURNS: u64 = 8;
/// First block that a content can have.
const FIRST: u64 = 24;
/// Not for contents, at the end: the copy of the superblock, and a block that older systems use.
const TAIL: u64 = 2;
/// Where older systems look for their list of contents. What is there tells them that this disk is not for them: they would
/// take it for a new one, and lose everything.
const MARKS: [u64; 3] = [64, 128, 192];
/// The smallest disk: 2 MiB.
const SMALLEST: u64 = 512;

pub(super) fn root_place(generation: u64) -> [u64; 2] {
    ROOTS.map(|first| first + generation % TURNS)
}

/// The blocks for contents that a disk of this size has.
pub(super) fn all_space(blocks: u64) -> ExofsResult<Space> {
    let mut space = Space::new();
    space.give(Run { start: FIRST, count: blocks - TAIL - FIRST })?;
    MARKS.into_iter().try_for_each(|mark| space.take_these(Run { start: mark, count: 1 }))?;
    Ok(space)
}

const MAGIC: u32 = 0x4558_4F49;
const HEADER: usize = 72;
/// In the marks, for this system: what this is, then the secret of the disk, and a checksum.
const OURS: &[u8; 8] = b"EXOFS3MK";

/// A header of the catalog of older systems, with a version that they do not know. `is_made`: the first root is there.
fn mark(secret: &Secret, is_made: bool) -> [u8; BLOCK] {
    let mut out = [0; BLOCK];
    out[..4].copy_from_slice(&MAGIC.to_le_bytes());
    out[4..6].copy_from_slice(&3u16.to_le_bytes());
    out[8..16].copy_from_slice(&1u64.to_le_bytes());
    out[32..40].copy_from_slice(&(HEADER as u64).to_le_bytes());
    let sum = blake3::hash(&out[..40]);
    out[40..HEADER].copy_from_slice(sum.as_bytes());
    let own = &mut out[HEADER..];
    own[..8].copy_from_slice(OURS);
    own[8..16].copy_from_slice(&secret[0].to_le_bytes());
    own[16..24].copy_from_slice(&secret[1].to_le_bytes());
    own[24..32].copy_from_slice(&u64::from(is_made).to_le_bytes());
    let sum = format::sum(&own[..32]);
    own[32..36].copy_from_slice(&sum.to_le_bytes());
    out
}

/// `None`: this is not a mark, or not a good one.
fn read_mark(block: &Bytes) -> Option<(Secret, bool)> {
    let own = &block[HEADER..];
    let number = |at: usize| u64::from_le_bytes(core::array::from_fn(|i| own[at + i]));
    (own[..8] == *OURS && own[32..36] == format::sum(&own[..32]).to_le_bytes()).then(|| ([number(8), number(16)], number(24) != 0))
}

/// True if a content may have this block.
pub(super) fn is_for_contents(block: u64, blocks: u64) -> bool {
    is_inside(Run { start: block, count: 1 }, blocks) && !MARKS.contains(&block)
}

/// Prepares a disk that has nothing. It is a store once its first checkpoint is written.
pub(super) fn new_disk(disk: &Disk) -> ExofsResult<(Root, Space)> {
    if disk.blocks() < SMALLEST {
        return Err(ExofsError::NoSpace);
    }
    let mut space = all_space(disk.blocks())?;
    let root = new_root(disk, &mut space)?;
    Ok((root, space))
}

/// Tells older systems that this disk is not for them any more and, before the first root, this one that it has nothing yet.
pub(super) fn write_marks(disk: &Disk, secret: &Secret, is_made: bool) -> ExofsResult<()> {
    let is_written = |&block: &u64| disk.read_one(block).is_ok_and(|bytes| read_mark(&bytes) == Some((*secret, is_made)));
    if MARKS.iter().all(is_written) {
        return Ok(());
    }
    MARKS.into_iter().try_for_each(|block| disk.write(block, &mark(secret, is_made)))?;
    disk.flush()
}

/// Two draws of the hash that names use, whose key is another one at each start.
fn new_secret() -> Secret {
    [b"disk 1", b"disk 2"].map(|part| crate::fs::exofs::path::path_index::hash_of(part))
}

/// A root without a checkpoint yet, and with room for its log.
pub(super) fn new_root(disk: &Disk, space: &mut Space) -> ExofsResult<Root> {
    let blocks = disk.blocks();
    let room = (blocks / 256).clamp(8, 2048);
    let mut log = [Run { start: 0, count: room }; 2];
    for (run, near) in log.iter_mut().zip([MARKS[2] + 1, blocks / 2]) {
        *run = match space.take(room, near)?[..] {
            [run] => run,
            _ => return Err(ExofsError::NoSpace),
        };
    }
    Ok(Root { generation: 0, blocks, log, sequence: 1, log_at: 0, checkpoint_blocks: 0, checkpoint: [Vec::new(), Vec::new()], secret: new_secret() })
}

fn is_inside(run: Run, blocks: u64) -> bool {
    run.start >= FIRST && run.start.checked_add(run.count).is_some_and(|end| end <= blocks - TAIL)
}

/// The places of the roots, by turn. `None`: what is there is not a root, or not a good one, or cannot be read. All of them have
/// one once a disk is made: see [`fill_places`].
type Places = [[Option<Root>; 2]; TURNS as usize];

fn read_places(disk: &Disk) -> Places {
    core::array::from_fn(|turn| root_place(turn as u64).map(|place| disk.read_one(place).ok().and_then(|bytes| Root::read(&bytes))))
}

/// The newest good root. The other value tells that a newer one may have been there.
fn newest(places: &Places) -> (Option<&Root>, bool) {
    let root = places.iter().flatten().flatten().max_by_key(|root| root.generation);
    // If the power has gone while the first copy of the next one was written, the second one is still the former one.
    let is_lost = root.is_none_or(|root| places[((root.generation + 1) % TURNS) as usize].iter().all(Option::is_none));
    (root, is_lost)
}

/// Puts this root, the last one, wherever there is none.
pub(super) fn fill_places(disk: &Disk, root: &Root) -> ExofsResult<()> {
    let bytes = root.write()?;
    let is_empty = |&place: &u64| !disk.read_one(place).is_ok_and(|bytes| Root::read(&bytes).is_some());
    let mut is_written = false;
    for place in (0..TURNS).flat_map(root_place).filter(is_empty) {
        disk.write(place, &bytes)?;
        is_written = true;
    }
    if is_written { disk.flush() } else { Ok(()) }
}

/// What this system has left on a disk.
pub(super) enum Found<T> {
    It(T),
    /// The power has gone before its first root was there: it is still a new disk.
    Unfinished,
    Nothing,
}

fn find_root(disk: &Disk) -> ExofsResult<Found<Root>> {
    if disk.blocks() < SMALLEST {
        return Ok(Found::Nothing);
    }
    let places = read_places(disk);
    let (root, is_lost) = newest(&places);
    let marks = MARKS.map(|place| disk.read_one(place).ok().and_then(|bytes| read_mark(&bytes)));
    let is_unfinished = marks.iter().flatten().any(|(_, is_made)| !is_made) && !marks.iter().flatten().any(|(_, is_made)| *is_made);
    let secret = marks.iter().flatten().next().map(|(secret, _)| *secret);
    let root = match (root, secret) {
        // The other places are not filled yet if it is the first one.
        (Some(root), _) if !is_lost || is_unfinished => root.clone(),
        // It was a store, or it is the disk of another system.
        (None, None) => return Ok(Found::Nothing),
        (None, Some(_)) if is_unfinished => return Ok(Found::Unfinished),
        (root, secret) => {
            let known = root.map(|root| root.secret).or(secret);
            let found = super::salvage::find_root(disk, known)?;
            let newest = found.into_iter().chain(root.cloned()).max_by_key(|root| root.generation);
            // Nothing says where its contents are: it is left as it is.
            newest.ok_or(ExofsError::CorruptedStructure)?
        }
    };
    check_root(disk, root).map(Found::It)
}

fn check_root(disk: &Disk, root: Root) -> ExofsResult<Root> {
    let [first, second] = root.log;
    let is_good = root.blocks >= SMALLEST && first.count == second.count && root.log_at < first.count
        && [first, second].iter().chain(root.checkpoint.iter().flatten()).all(|&run| is_inside(run, root.blocks));
    match is_good {
        // It was copied to a smaller disk: a part of the contents is not there.
        _ if root.blocks > disk.blocks() => Err(ExofsError::InvalidSize),
        true => Ok(root),
        false => Err(ExofsError::CorruptedStructure),
    }
}

/// With an attack on the places of the roots, for the bench that breaks things while the system runs.
#[cfg(any(test, feature = "phoenix-fault-injection"))]
pub fn a_torn_root_is_left_out() -> bool {
    const LAST: u64 = 102;
    let write = |generation| {
        let root = Root { generation, blocks: SMALLEST, log: [Run { start: FIRST, count: 8 }; 2], sequence: 1, log_at: 0, checkpoint_blocks: 0, checkpoint: Default::default(), secret: [1, 2] };
        root.write().ok().and_then(|bytes| <Bytes>::try_from(&bytes[..]).ok())
    };
    // The power has cut the last one in its first copy, or in both of them.
    [1, 2].into_iter().all(|torn| {
        let mut places: Places = Default::default();
        for generation in LAST - TURNS + 1..=LAST {
            for (copy, place) in places[(generation % TURNS) as usize].iter_mut().enumerate() {
                let mut bytes = write(generation);
                if let Some(bytes) = bytes.as_mut().filter(|_| generation == LAST && copy < torn) {
                    bytes[BLOCK / 2..].fill(0xA5);
                }
                *place = bytes.as_ref().and_then(Root::read);
            }
        }
        let (root, is_lost) = newest(&places);
        root.map(|root| root.generation) == Some(if torn == 1 { LAST } else { LAST - 1 }) && is_lost == (torn == 2)
    })
}

/// True if this disk is for this system or for one before it, even damaged: it must never pass for a blank one.
pub(super) fn is_ours(disk: &Disk) -> ExofsResult<bool> {
    for place in MARKS.into_iter().filter(|&place| place < disk.blocks()) {
        if disk.read_one(place)?[..4] == MAGIC.to_le_bytes() {
            return Ok(true);
        }
    }
    Ok(disk.blocks() >= SMALLEST && (0..TURNS).flat_map(root_place).any(|place| disk.read_one(place).is_ok_and(|bytes| Root::read(&bytes).is_some())))
}

pub(super) fn load(disk: &Disk) -> ExofsResult<Found<State>> {
    let mut state = State::new();
    let root = match find_root(disk)? {
        Found::It(root) => root,
        Found::Unfinished => return Ok(Found::Unfinished),
        Found::Nothing => return Ok(Found::Nothing),
    };
    read_checkpoint(disk, &root, &mut state)?;
    // The disk is larger than it was.
    state.space.give(Run { start: root.blocks - TAIL, count: disk.blocks() - root.blocks })?;
    read_log(disk, &root, &mut state)?;
    state.root = Some(root);
    if state.damaged != 0 || state.must_look {
        find_free_blocks(disk, &mut state)?;
        state.must_look = false;
        // The next save writes everything again, in both copies.
        state.is_in_doubt = true;
    }
    Ok(Found::It(state))
}

/// Every place of a content, its tables included. Without its table, a part of a content is lost, and so are its blocks.
fn each_place(disk: &Disk, content: &Content, act: &mut dyn FnMut(Place)) -> ExofsResult<()> {
    for &place in &content.places {
        act(place);
        if has_tables(content.size) && place.block != 0 {
            match disk.read_one(place.block) {
                Ok(bytes) if sum(&bytes[..]) == place.sum => read_table(&bytes).into_iter().for_each(&mut *act),
                Err(ExofsError::NoMemory) => return Err(ExofsError::NoMemory),
                _ => {}
            }
        }
    }
    Ok(())
}

/// Some records are lost: the blocks that nothing refers to are looked for.
fn find_free_blocks(disk: &Disk, state: &mut State) -> ExofsResult<()> {
    let mut space = all_space(disk.blocks())?;
    let mut take = |block: u64| space.take_these(Run { start: block, count: 1 }).is_ok();
    let mut damaged = 0;
    let runs = state.root.iter().flat_map(|root| root.log.iter().chain(root.checkpoint.iter().flatten()));
    runs.for_each(|run| (run.start..run.end()).for_each(|block| damaged += u64::from(!take(block))));
    for content in state.contents.values() {
        each_place(disk, content, &mut |place| damaged += u64::from(place.block != 0 && !take(place.block)))?;
    }
    let newest = state.contents.values().map(|content| content.since).chain(state.rights.values().map(|(since, _)| *since)).max();
    state.past.rebuild(newest.unwrap_or(0), |content, act| each_place(disk, content, act), take)?;
    state.space = space;
    state.damaged += damaged;
    Ok(())
}

/// Follows the contents that need several records in a checkpoint: each one starts with the last place of the one before, and only
/// the last one is not full. When one of them is lost, what it said is told to be lost: it must not be taken for zeros.
#[derive(Default)]
struct Parts {
    /// The content that is not complete, until when it was there, and its last place that is known.
    open: Option<(BlobId, Option<u32>, (u32, Place))>,
}

impl Parts {
    fn apply(&mut self, state: &mut State, record: Record, blocks: u64) -> ExofsResult<()> {
        let Record::Content { blob, since, size, is_whole, ref places } = record else {
            // What comes before a record of the past is not between two of them.
            if !matches!(record, Record::Until(_)) {
                self.end(state)?;
            }
            return apply(state, record, blocks);
        };
        let (died, first, last) = (state.until, places.first().copied(), places.last().copied());
        let last = last.filter(|_| places.len() == PLACES_AT_ONCE);
        let before = self.open.filter(|(open, until, _)| !is_whole && (*open, *until) == (blob, died));
        match (before, first) {
            (Some((.., known)), Some(first)) if known == first => apply(state, record, blocks)?,
            _ if is_whole => {
                self.end(state)?;
                apply(state, record, blocks)?;
            }
            _ if state.damaged == 0 => return Err(ExofsError::CorruptedStructure),
            // One is lost before this one, that may be the first of all.
            (before, first) => {
                if before.is_none() {
                    self.end(state)?;
                    state.until = died;
                    apply(state, Record::Content { blob, since, size, is_whole: true, places: Vec::new() }, blocks)?;
                    state.until = died;
                }
                let from = before.map_or(0, |(.., (index, _))| index + 1);
                apply(state, record, blocks)?;
                lose(state, blob, died, from, first.map(|(index, _)| index));
            }
        }
        self.open = last.map(|last| (blob, died, last));
        Ok(())
    }

    /// Nothing more comes for the content that is open.
    fn end(&mut self, state: &mut State) -> ExofsResult<()> {
        let Some((blob, died, (last, _))) = self.open.take() else { return Ok(()) };
        if state.damaged == 0 {
            return Err(ExofsError::CorruptedStructure);
        }
        lose(state, blob, died, last + 1, None);
        Ok(())
    }
}

/// Nobody knows any more what the places of a content were from `from` on.
fn lose(state: &mut State, blob: BlobId, died: Option<u32>, from: u32, to: Option<u32>) {
    let content = match died {
        Some(died) => state.past.content_until_mut(blob, died),
        None => state.contents.get_mut(&blob),
    };
    if let Some(content) = content {
        let to = to.map_or(content.places.len(), |to| to as usize);
        content.places.iter_mut().take(to).skip(from as usize).for_each(|place| *place = Place::LOST);
    }
}

fn read_checkpoint(disk: &Disk, root: &Root, state: &mut State) -> ExofsResult<()> {
    const AT_ONCE: u64 = 64;
    let [first, second] = &root.checkpoint;
    let mut bytes = Vec::new();
    let mut parts = Parts::default();
    // The first block is a copy of the root.
    let mut index = 1;
    while index < root.checkpoint_blocks {
        // As many as follow each other in the first copy.
        let start = nth(first, index).ok_or(ExofsError::CorruptedStructure)?;
        let last = AT_ONCE.min(root.checkpoint_blocks - index);
        let count = (1..last).take_while(|i| nth(first, index + i) == Some(start + i)).count() as u64 + 1;
        bytes.clear();
        bytes.try_reserve(count as usize * BLOCK).map_err(|_| ExofsError::NoMemory)?;
        bytes.resize(count as usize * BLOCK, 0);
        let is_read = disk.read(start, &mut bytes).is_ok();
        for block in bytes.as_chunks::<BLOCK>().0 {
            let mut apply = |record| parts.apply(state, record, disk.blocks());
            let result = if is_read { open_checkpoint(block, root.generation, index, &mut apply) } else { Err(ExofsError::IoError) };
            match result {
                Err(ExofsError::ChecksumMismatch | ExofsError::IoError) => {
                    let place = nth(second, index).ok_or(ExofsError::CorruptedStructure)?;
                    let other = disk.read_one(place).and_then(|block| open_checkpoint(&block, root.generation, index, &mut apply));
                    match other {
                        // What it said is lost. The rest is not.
                        Err(ExofsError::ChecksumMismatch | ExofsError::IoError) => state.damaged += 1,
                        other => other?,
                    }
                }
                result => result?,
            }
            index += 1;
        }
    }
    parts.end(state)
}

/// The saves since the checkpoint, up to the first one that is not whole: the power went while it was written.
fn read_log(disk: &Disk, root: &Root, state: &mut State) -> ExofsResult<()> {
    let room = root.log[0].count;
    (state.sequence, state.log_at) = (root.sequence, root.log_at);
    let mut used = 0;
    while used < room {
        let one = |run: Run| read_save(disk, run, state.log_at, state.sequence, room - used);
        let Some(bytes) = one(root.log[0]).or_else(|| one(root.log[1])) else { break };
        let sequence = state.sequence;
        open_log(&bytes, sequence, &mut |record| apply(state, record, disk.blocks()))?;
        let blocks = (bytes.len() / BLOCK) as u64;
        used += blocks;
        state.log_at = (state.log_at + blocks) % room;
        state.sequence += 1;
    }
    Ok(())
}

/// The save number `sequence`, if a good one starts at `at` in this copy of the log.
fn read_save(disk: &Disk, log: Run, at: u64, sequence: u64, most: u64) -> Option<Vec<u8>> {
    let first = disk.read_one(log.start + at).ok()?;
    let blocks = log_blocks(&first, sequence).filter(|&blocks| blocks <= most)?;
    let mut bytes = Vec::new();
    bytes.try_reserve_exact(blocks as usize * BLOCK).ok()?;
    bytes.resize(blocks as usize * BLOCK, 0);
    let (before, after) = bytes.split_at_mut(blocks.min(log.count - at) as usize * BLOCK);
    disk.read(log.start + at, before).ok()?;
    disk.read(log.start, after).ok()?;
    is_log(&bytes, sequence).then_some(bytes)
}

/// What a record says. Once some of them are lost, the others may not make sense: they are left out.
fn apply(state: &mut State, record: Record, blocks: u64) -> ExofsResult<()> {
    match apply_to_good(state, record, blocks) {
        Err(ExofsError::CorruptedStructure) if state.damaged != 0 => {
            state.damaged += 1;
            Ok(())
        }
        result => result,
    }
}

pub(super) fn apply_to_good(state: &mut State, record: Record, blocks: u64) -> ExofsResult<()> {
    let bad = Err(ExofsError::CorruptedStructure);
    // Only for the record that comes next.
    let until = state.until.take();
    match record {
        Record::Content { blob, since, size, is_whole, places } => {
            let count = places_of(size) as usize;
            if blocks_of(size) > blocks {
                return bad;
            }
            let former = until.map_or_else(|| state.contents.get(&blob), |died| state.past.content_until(blob, died));
            let mut content = match former {
                Some(old) if !is_whole => {
                    if has_tables(old.size) != has_tables(size) {
                        return bad;
                    }
                    old.clone()
                }
                None if !is_whole => return bad,
                _ => Content::default(),
            };
            (content.size, content.since) = (size, since);
            content.places.truncate(count);
            content.places.try_reserve_exact(count - content.places.len()).map_err(|_| ExofsError::NoMemory)?;
            content.places.resize(count, Place::NOWHERE);
            for (index, place) in places {
                let is_good = place.block == 0 || is_inside(Run { start: place.block, count: 1 }, blocks);
                *content.places.get_mut(index as usize).filter(|_| is_good).ok_or(ExofsError::CorruptedStructure)? = place;
            }
            match until {
                Some(died) => state.past.put_content(blob, died, content),
                None => state.put(blob, content),
            }
        }
        Record::Gone(blob) => state.remove(&blob),
        Record::Rights(blob, since, rights) => match until {
            Some(died) => state.past.put_rights(blob, died, (since, rights)),
            None => state.put_rights(blob, Some((since, rights))),
        },
        Record::NoRights(blob) => state.put_rights(blob, None),
        Record::Taken(run) => state.space.take_these(run)?,
        Record::Free(run) if is_inside(run, blocks) => state.space.give(run)?,
        Record::Kept { born, died, run } if is_inside(run, blocks) => state.past.put_blocks(born, died, run),
        Record::Free(_) | Record::Kept { .. } => return bad,
        Record::Clock(seconds) => state.set_clock(seconds),
        Record::Point(number, point) => state.past.add_point(number, point)?,
        Record::PointOver(number) => {
            for run in state.past.end_point(number) {
                state.space.give(run)?;
            }
        }
        Record::Until(died) => state.until = Some(died),
        Record::Look => state.must_look = true,
    }
    Ok(())
}
