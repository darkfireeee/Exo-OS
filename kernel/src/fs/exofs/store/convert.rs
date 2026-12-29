//! A disk of the system before this one: one list of contents, each one in a single piece, with one checksum.
//!
//! The contents stay where they are. What says where they are is written in blocks that the old system does not use, and its
//! list is still good until the first root is there: a power cut leaves one disk or the other.

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::vec::Vec;

use super::disk::Disk;
use super::engine::{blocks_of, has_tables, places_of, Content, State};
use super::format::{sum, write_table, Place, Run, BLOCK, TABLE};
use super::load::{all_space, is_for_contents, new_root};
use crate::fs::exofs::core::blob_id::crc32c::crc32c_update;
use crate::fs::exofs::core::{BlobId, ExofsError, ExofsResult};
use crate::fs::exofs::path::path_index::for_each_raw_name;
use crate::fs::exofs::syscall::{attributes, blob_names};

const MAGIC: [u8; 4] = 0x4558_4F49u32.to_le_bytes();
const HEADER: usize = 72;
const ENTRY: usize = 64;
/// First block of the two copies of the list, and their size: on a disk of more than 3 MiB, and on a smaller one.
const COPIES: [u64; 2] = [64, 192];
const COPIES_SMALL: [u64; 2] = [64, 128];
const SIZE: u64 = 128;
const SMALL: u64 = 0x301;

struct Old {
    blob: BlobId,
    start: u64,
    size: u64,
    /// Of the whole content. 0: nobody knows.
    sum: u32,
}

enum Copy {
    Nothing,
    /// Its age, and what it says.
    Good(u64, Vec<Old>),
    Damaged,
    /// Of another system: this disk is not for us.
    Unknown,
}

/// The first systems of all had one copy, without a checksum: header, contents, free blocks.
const FIRST_HEADER: usize = 32;
const FREE: usize = 16;

fn number(bytes: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(core::array::from_fn(|i| bytes[at + i]))
}

/// The contents and the size of a list. `None` if it is not whole.
fn size_of(bytes: &[u8], header: usize) -> Option<(usize, usize)> {
    let counts = number(bytes, 16);
    let (contents, free) = ((counts & u64::from(u32::MAX)) as usize, (counts >> 32) as usize);
    let size = header + contents * ENTRY + free * FREE;
    (size <= bytes.len()).then_some((contents, size))
}

fn is_checked(bytes: &[u8]) -> bool {
    size_of(bytes, HEADER).is_some_and(|(_, size)| {
        let mut hasher = blake3::Hasher::new();
        // One damaged byte is not another version: with the right number, the checksum is good.
        hasher.update(&bytes[..4]).update(&2u16.to_le_bytes()).update(&bytes[6..40]).update(&bytes[HEADER..size]);
        number(bytes, 32) == size as u64 && hasher.finalize().as_bytes()[..] == bytes[40..HEADER]
    })
}

fn entries(bytes: &[u8], header: usize, contents: usize) -> ExofsResult<Option<Vec<Old>>> {
    let mut all = Vec::new();
    all.try_reserve_exact(contents).map_err(|_| ExofsError::NoMemory)?;
    for entry in bytes[header..].chunks_exact(ENTRY).take(contents) {
        let last = number(entry, 56);
        // Its blocks were as large as ours.
        if last as u32 as usize != BLOCK {
            return Ok(None);
        }
        all.push(Old { blob: BlobId(core::array::from_fn(|i| entry[i])), start: number(entry, 32), size: number(entry, 48), sum: (last >> 32) as u32 });
    }
    Ok(Some(all))
}

fn read_copy(bytes: &[u8]) -> ExofsResult<Copy> {
    if bytes.iter().all(|&byte| byte == 0) {
        return Ok(Copy::Nothing);
    }
    if bytes[..4] != MAGIC {
        return Ok(Copy::Damaged);
    }
    let (age, header) = match u16::from_le_bytes([bytes[4], bytes[5]]) {
        _ if is_checked(bytes) => (number(bytes, 8), HEADER),
        1 => (0, FIRST_HEADER),
        2 => return Ok(Copy::Damaged),
        _ => return Ok(Copy::Unknown),
    };
    let Some((contents, _)) = size_of(bytes, header) else { return Ok(Copy::Damaged) };
    Ok(entries(bytes, header, contents)?.map_or(Copy::Unknown, |list| Copy::Good(age, list)))
}

/// The list of the old system. `None`: this disk is new.
fn read_list(disk: &Disk) -> ExofsResult<Option<Vec<Old>>> {
    let (starts, size) = if disk.blocks() > SMALL + 2 { (COPIES, SIZE) } else { (COPIES_SMALL, SIZE / 2) };
    if disk.blocks() < starts[1] + size {
        return Ok(None);
    }
    let read = |start: u64, blocks: u64| {
        let mut bytes = Vec::new();
        bytes.try_reserve_exact(blocks as usize * BLOCK).map_err(|_| ExofsError::NoMemory)?;
        bytes.resize(blocks as usize * BLOCK, 0);
        disk.read(start, &mut bytes).map(|()| bytes)
    };
    let mut first = read_copy(&read(starts[0], size)?)?;
    let second = read_copy(&read(starts[1], size)?)?;
    if matches!((&first, &second), (Copy::Damaged, Copy::Damaged)) && size != SIZE {
        // The single copy of the first systems went on where the second one is now.
        first = read_copy(&read(starts[0], SIZE)?)?;
    }
    match (first, second) {
        (Copy::Unknown, _) | (_, Copy::Unknown) => Err(ExofsError::IncompatibleVersion),
        (Copy::Good(first, a), Copy::Good(second, b)) => Ok(Some(if first > second { a } else { b })),
        (Copy::Good(_, list), _) | (_, Copy::Good(_, list)) => Ok(Some(list)),
        (Copy::Nothing, Copy::Nothing) => Ok(None),
        // The system before this one can still repair it.
        _ => Err(ExofsError::CorruptedStructure),
    }
}

/// Reads a content by some blocks at a time. True if it is what was written.
fn read(disk: &Disk, old: &Old, mut take: impl FnMut(u64, &[u8]) -> ExofsResult<()>) -> ExofsResult<bool> {
    const AT_ONCE: u64 = 64;
    let mut bytes = Vec::new();
    let mut checksum = 0;
    for first in (0..blocks_of(old.size)).step_by(AT_ONCE as usize) {
        let count = AT_ONCE.min(blocks_of(old.size) - first) as usize;
        bytes.clear();
        bytes.try_reserve(count * BLOCK).map_err(|_| ExofsError::NoMemory)?;
        bytes.resize(count * BLOCK, 0);
        disk.read(old.start + first, &mut bytes)?;
        let inside = (old.size - first * BLOCK as u64).min(bytes.len() as u64) as usize;
        checksum = crc32c_update(checksum, &bytes[..inside]);
        // What was after the end was never told to anybody.
        bytes[inside..].fill(0);
        take(first, &bytes)?;
    }
    let checksum = if checksum == 0 { u32::MAX } else { checksum };
    Ok(old.size == 0 || old.sum == 0 || old.sum == checksum)
}

/// A whole content, and whether it is good.
fn read_any(disk: &Disk, old: &Old) -> ExofsResult<(Vec<u8>, bool)> {
    let mut out = Vec::new();
    let is_good = read(disk, old, |_, bytes| {
        out.try_reserve(bytes.len()).map_err(|_| ExofsError::NoMemory)?;
        out.extend_from_slice(bytes);
        Ok(())
    })?;
    out.truncate(old.size as usize);
    Ok((out, is_good))
}

/// `None` if it is damaged.
fn read_all(disk: &Disk, old: &Old) -> ExofsResult<Option<Vec<u8>>> {
    read_any(disk, old).map(|(bytes, is_good)| is_good.then_some(bytes))
}

/// How many names each content has. `None` if a list of names cannot be read: nobody knows then what has none.
fn count_names(disk: &Disk, list: &BTreeMap<BlobId, Old>) -> ExofsResult<Option<BTreeMap<BlobId, u32>>> {
    let mut names = BTreeMap::new();
    let mut todo = Vec::new();
    let mut seen = BTreeSet::new();
    todo.push(blob_names::ROOT);
    names.insert(blob_names::ROOT, 1);
    while let Some(folder) = todo.pop() {
        let Some(old) = list.get(&folder).filter(|_| seen.insert(folder)) else { continue };
        let Some(bytes) = read_all(disk, old)? else { return Ok(None) };
        let read = for_each_raw_name(&bytes, |_, object, kind| {
            let blob = BlobId(object.0);
            *names.entry(blob).or_insert(0) += 1;
            if kind == blob_names::KIND_DIRECTORY {
                todo.push(blob);
            }
        });
        if read.is_err() {
            return Ok(None);
        }
    }
    Ok(Some(names))
}

/// The state of a disk of the old system, for its first checkpoint. `None`: this disk is new.
pub(super) fn convert(disk: &Disk) -> ExofsResult<Option<State>> {
    let Some(list) = read_list(disk)? else { return Ok(None) };
    let mut list: BTreeMap<BlobId, Old> = list.into_iter().map(|old| (old.blob, old)).collect();
    let is_inside = |old: &Old| old.start.checked_add(blocks_of(old.size)).is_some_and(|end| end <= disk.blocks());
    // Nothing is written before all that the list says makes sense.
    if !list.values().all(|old| old.size == 0 || is_inside(old)) {
        return Err(ExofsError::CorruptedStructure);
    }
    let mut state = State::new();
    let mut space = all_space(disk.blocks())?;
    let names = count_names(disk, &list)?;
    // The folders have to be repaired, and the names looked for.
    state.damaged += u64::from(names.is_none());

    // The rights were a content of their own.
    let rights = list.remove(&attributes::old_list_blob());
    if let Some(old) = rights {
        let (bytes, is_good) = read_any(disk, &old)?;
        let good = Some(&bytes).filter(|_| is_good).and_then(|bytes| attributes::decode_old_list(bytes));
        // Whatever can be read of a damaged one, for the owners only. The others are for `root`.
        state.damaged += u64::from(good.is_none());
        let rights = match good {
            Some(rights) => rights,
            None => attributes::decode_damaged_list(&bytes)?,
        };
        rights.into_iter().filter(|(blob, _)| list.contains_key(blob)).for_each(|(blob, rights)| state.put_rights(blob, Some((0, rights))));
    }
    // What has no name is a file that was removed, or what a save of the old system wrote for itself.
    if let Some(names) = &names {
        let kept = crate::security::activity::on_disk::copies_in(list.get(&crate::security::activity::on_disk::list_blob()).and_then(|old| read_all(disk, old).ok()?));
        list.retain(|blob, _| names.contains_key(blob) || kept.contains(blob));
    }
    // One block after the other: two contents that say that they have the same one are not both right.
    for old in list.values() {
        for block in old.start..old.start + blocks_of(old.size) {
            if is_for_contents(block, disk.blocks()) {
                space.take_these(Run { start: block, count: 1 })?;
            }
        }
    }
    // Its list has to stay as it is until the new one is there.
    for run in [Run { start: 65, count: 63 }, Run { start: 129, count: 63 }, Run { start: 193, count: 127 }] {
        for block in run.start..run.end().min(disk.blocks() - 2) {
            let one = Run { start: block, count: 1 };
            if space.take_these(one).is_ok() {
                state.leaving.push(one);
            }
        }
    }
    let root = new_root(disk, &mut space)?;
    for old in list.values() {
        let mut places: Vec<Place> = Vec::new();
        places.try_reserve_exact(blocks_of(old.size) as usize).map_err(|_| ExofsError::NoMemory)?;
        let is_good = read(disk, old, |first, bytes| {
            for (i, block) in bytes.as_chunks::<BLOCK>().0.iter().enumerate() {
                let own = old.start + first + i as u64;
                let place = if is_for_contents(own, disk.blocks()) && (first + i as u64 + 1) * BLOCK as u64 <= old.size {
                    own
                } else {
                    // A place that this system keeps for itself, or a last block with something after the end.
                    let new = space.take(1, own)?[0].start;
                    disk.write(new, block)?;
                    if is_for_contents(own, disk.blocks()) {
                        state.leaving.push(Run { start: own, count: 1 });
                    }
                    new
                };
                places.push(Place { block: place, sum: sum(block), born: 0 });
            }
            Ok(())
        })?;
        if !is_good {
            // It was damaged, and it stays so: nobody must take it for good.
            places.iter_mut().for_each(|place| place.sum ^= 1);
        }
        let mut content = Content { size: old.size, places, ..Content::default() };
        if has_tables(old.size) {
            let mut tables = Vec::new();
            tables.try_reserve_exact(places_of(old.size) as usize).map_err(|_| ExofsError::NoMemory)?;
            for part in content.places.chunks(TABLE) {
                let table = core::array::from_fn(|i| part.get(i).copied().unwrap_or(Place::NOWHERE));
                let bytes = write_table(&table);
                let block = space.take(1, part[0].block)?[0].start;
                disk.write(block, &bytes)?;
                tables.push(Place { block, sum: sum(&bytes), born: 0 });
            }
            content.places = tables;
        }
        state.put(old.blob, content);
        // Files that a program had open once they were removed have none: they are gone since.
        let count = names.as_ref().and_then(|names| names.get(&old.blob)).copied();
        let more_names = match (&names, count) {
            (None, _) => attributes::NOBODY_KNOWS,
            (Some(_), count) => count.map_or(0, |count| count as i32 - 1),
        };
        if more_names != 0 {
            let (_, rights) = state.rights.get(&old.blob).copied().unwrap_or_default();
            state.put_rights(old.blob, Some((0, attributes::Attributes { more_names, ..rights })));
        }
    }
    state.space = space;
    state.root = Some(root);
    Ok(Some(state))
}
