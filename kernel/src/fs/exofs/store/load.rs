//! What a disk has when the machine starts: the last checkpoint, then the saves that came after it.

use alloc::vec::Vec;

use super::disk::Disk;
use super::engine::{blocks_of, has_tables, nth, places_of, Content, State};
use super::format::{is_log, log_blocks, open_checkpoint, open_log, read_table, sum, Place, Record, Root, Run, BLOCK};
use super::space::Space;
use crate::fs::exofs::core::{ExofsError, ExofsResult};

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
fn all_space(blocks: u64) -> ExofsResult<Space> {
    let mut space = Space::new();
    space.give(Run { start: FIRST, count: blocks - TAIL - FIRST })?;
    MARKS.into_iter().try_for_each(|mark| space.take_these(Run { start: mark, count: 1 }))?;
    Ok(space)
}

/// A header of the catalog of older systems, with a version that they do not know.
fn mark() -> [u8; BLOCK] {
    const MAGIC: u32 = 0x4558_4F49;
    const HEADER: usize = 72;
    let mut out = [0; BLOCK];
    out[..4].copy_from_slice(&MAGIC.to_le_bytes());
    out[4..6].copy_from_slice(&3u16.to_le_bytes());
    out[8..16].copy_from_slice(&1u64.to_le_bytes());
    out[32..40].copy_from_slice(&(HEADER as u64).to_le_bytes());
    let sum = blake3::hash(&out[..40]);
    out[40..HEADER].copy_from_slice(sum.as_bytes());
    out
}

/// Prepares a disk that has nothing. It is a store once its first checkpoint is written.
pub(super) fn new_disk(disk: &Disk) -> ExofsResult<(Root, Space)> {
    let blocks = disk.blocks();
    if blocks < SMALLEST {
        return Err(ExofsError::NoSpace);
    }
    let mut space = all_space(blocks)?;
    let room = (blocks / 256).clamp(8, 2048);
    let mut log = [Run { start: 0, count: room }; 2];
    for (run, near) in log.iter_mut().zip([MARKS[2] + 1, blocks / 2]) {
        *run = match space.take(room, near)?[..] {
            [run] => run,
            _ => return Err(ExofsError::NoSpace),
        };
    }
    MARKS.into_iter().try_for_each(|block| disk.write(block, &mark()))?;
    let root = Root { generation: 0, blocks, log, sequence: 1, log_at: 0, checkpoint_blocks: 0, checkpoint: [Vec::new(), Vec::new()] };
    Ok((root, space))
}

fn is_inside(run: Run, blocks: u64) -> bool {
    run.start >= FIRST && run.start.checked_add(run.count).is_some_and(|end| end <= blocks - TAIL)
}

/// The newest good root. `None`: this disk has no store.
fn find_root(disk: &Disk) -> ExofsResult<Option<Root>> {
    if disk.blocks() < SMALLEST {
        return Ok(None);
    }
    let mut roots: Vec<Root> = Vec::new();
    for place in (0..TURNS).flat_map(root_place) {
        // One that cannot be read is like one that is damaged: the other copy is elsewhere.
        roots.extend(disk.read_one(place).ok().and_then(|bytes| Root::read(&bytes)));
    }
    let Some(root) = roots.into_iter().max_by_key(|root| root.generation) else { return Ok(None) };
    let [first, second] = root.log;
    let is_good = root.blocks >= SMALLEST && first.count == second.count && root.log_at < first.count
        && [first, second].iter().chain(root.checkpoint.iter().flatten()).all(|&run| is_inside(run, root.blocks));
    match is_good {
        // It was copied to a smaller disk: a part of the contents is not there.
        _ if root.blocks > disk.blocks() => Err(ExofsError::InvalidSize),
        true => Ok(Some(root)),
        false => Err(ExofsError::CorruptedStructure),
    }
}

/// True if this disk has a store.
pub(super) fn has_store(disk: &Disk) -> ExofsResult<bool> {
    find_root(disk).map(|root| root.is_some())
}

pub(super) fn load(disk: &Disk) -> ExofsResult<State> {
    let mut state = State::new();
    let Some(root) = find_root(disk)? else { return Ok(state) };
    read_checkpoint(disk, &root, &mut state)?;
    // The disk is larger than it was.
    state.space.give(Run { start: root.blocks - TAIL, count: disk.blocks() - root.blocks })?;
    read_log(disk, &root, &mut state)?;
    state.root = Some(root);
    if state.damaged != 0 {
        find_free_blocks(disk, &mut state)?;
        // The next save writes everything again, in both copies.
        state.is_in_doubt = true;
    }
    Ok(state)
}

/// Some records are lost: the blocks that nothing refers to are looked for.
fn find_free_blocks(disk: &Disk, state: &mut State) -> ExofsResult<()> {
    let mut space = all_space(disk.blocks())?;
    let mut damaged = 0;
    let mut take = |block: u64| {
        if block != 0 && space.take_these(Run { start: block, count: 1 }).is_err() {
            damaged += 1;
        }
    };
    let runs = state.root.iter().flat_map(|root| root.log.iter().chain(root.checkpoint.iter().flatten()));
    runs.for_each(|run| (run.start..run.end()).for_each(&mut take));
    for content in state.contents.values() {
        for place in &content.places {
            take(place.block);
            if has_tables(content.size) && *place != Place::NOWHERE {
                // Without its table, a part of a content is lost, and so are its blocks.
                let table = disk.read_one(place.block).ok().filter(|bytes| sum(&bytes[..]) == place.sum);
                table.iter().for_each(|bytes| read_table(bytes).iter().for_each(|place| take(place.block)));
            }
        }
    }
    state.space = space;
    state.damaged += damaged;
    Ok(())
}

fn read_checkpoint(disk: &Disk, root: &Root, state: &mut State) -> ExofsResult<()> {
    const AT_ONCE: u64 = 64;
    let [first, second] = &root.checkpoint;
    let mut bytes = Vec::new();
    let mut index = 0;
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
            let mut apply = |record| apply(state, record, disk.blocks());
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
    Ok(())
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

fn apply_to_good(state: &mut State, record: Record, blocks: u64) -> ExofsResult<()> {
    let bad = Err(ExofsError::CorruptedStructure);
    match record {
        Record::Content { blob, size, is_whole, places } => {
            let count = places_of(size) as usize;
            if blocks_of(size) > blocks {
                return bad;
            }
            let mut content = match state.contents.get(&blob) {
                Some(old) if !is_whole => {
                    if has_tables(old.size) != has_tables(size) {
                        return bad;
                    }
                    old.clone()
                }
                None if !is_whole => return bad,
                _ => Content::default(),
            };
            content.size = size;
            content.places.truncate(count);
            content.places.try_reserve_exact(count - content.places.len()).map_err(|_| ExofsError::NoMemory)?;
            content.places.resize(count, Place::NOWHERE);
            for (index, place) in places {
                let is_good = place.block == 0 || is_inside(Run { start: place.block, count: 1 }, blocks);
                *content.places.get_mut(index as usize).filter(|_| is_good).ok_or(ExofsError::CorruptedStructure)? = place;
            }
            state.put(blob, content);
        }
        Record::Gone(blob) => state.remove(&blob),
        Record::Rights(blob, rights) => state.put_rights(blob, Some(rights)),
        Record::NoRights(blob) => state.put_rights(blob, None),
        Record::Taken(run) => state.space.take_these(run)?,
        Record::Free(run) if is_inside(run, blocks) => state.space.give(run)?,
        Record::Free(_) => return bad,
    }
    Ok(())
}
