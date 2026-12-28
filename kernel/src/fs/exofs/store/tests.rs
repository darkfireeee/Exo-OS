//! Attacks on the store: the power goes at every write, the disk refuses, blocks are damaged, there is no room.

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::Ordering;

use super::engine::{has_tables, Change, Save, Store, TEST_NS};
use super::format::{Place, Run, BLOCK, PLACES_AT_ONCE, TABLE};
use super::page::Page;
use crate::fs::exofs::core::{BlobId, ExofsError, ExofsResult};
use crate::fs::exofs::syscall::attributes::Attributes;
use crate::fs::exofs::tests::support::{FailMode, MockBlockDevice, OrderedOp};

mod damaged;

/// More of them for a longer attack.
const SEEDS: u64 = 6;

struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, limit: u64) -> u64 {
        (self.next() >> 8) % limit
    }
}

fn blob(number: u64) -> BlobId {
    let mut id = [0x11; 32];
    id[..8].copy_from_slice(&(number.wrapping_mul(0x9E37_79B9_7F4A_7C15)).to_be_bytes());
    BlobId(id)
}

type Files = BTreeMap<u64, Vec<u8>>;

/// The store must always say what this says.
#[derive(Clone, Default, PartialEq)]
struct Model {
    files: Files,
    owners: BTreeMap<u64, u32>,
    /// What there was at each point.
    points: BTreeMap<u32, (Files, BTreeMap<u64, u32>)>,
}

impl Model {
    /// The next point, if the store makes it.
    fn point(&mut self, number: Option<u32>) {
        self.points.extend(number.map(|number| (number, (self.files.clone(), self.owners.clone()))));
    }

    fn end_points(&mut self, store: &Store) {
        let there: BTreeSet<u32> = store.points().into_iter().map(|(number, _)| number).collect();
        self.points.retain(|number, _| there.contains(number));
    }
}

/// What a program does between two saves.
#[derive(Default)]
struct Todo {
    changes: Vec<Change>,
    gone: Vec<BlobId>,
    rights: Vec<(BlobId, Option<Attributes>)>,
}

impl Todo {
    fn save(&self, store: &Store) -> ExofsResult<()> {
        store.save(&Save { changes: &self.changes, gone: &self.gone, rights: &self.rights })
    }
}

/// The blocks that differ, as the cache would tell them.
fn change(number: u64, old: &[u8], new: &[u8]) -> Change {
    let block = |bytes: &[u8], i: usize| {
        let mut out = [0u8; BLOCK];
        let bytes = bytes.get(i * BLOCK..).unwrap_or_default();
        let size = bytes.len().min(BLOCK);
        out[..size].copy_from_slice(&bytes[..size]);
        out
    };
    let blocks = (0..new.len().div_ceil(BLOCK)).filter(|&i| block(old, i) != block(new, i)).map(|i| {
        let bytes = block(new, i);
        (i as u64, (bytes != [0; BLOCK]).then(|| Page::with(None, 0, &bytes).unwrap()))
    });
    Change { blob: blob(number), size: new.len() as u64, kept: u64::MAX, blocks: blocks.collect(), is_file: true }
}

fn rights(owner: u32) -> Attributes {
    Attributes { mode: 0o100_600, uid: owner, ..Attributes::default() }
}

/// Changes some files of the model, and says how.
fn some_changes(model: &mut Model, random: &mut Random, largest: u64) -> Todo {
    let mut todo = Todo::default();
    let mut touched = BTreeSet::new();
    for _ in 0..1 + random.below(4) {
        let number = random.below(12);
        if !touched.insert(number) {
            continue;
        }
        let old = model.files.get(&number).cloned().unwrap_or_default();
        let mut new = old.clone();
        match random.below(8) {
            0 if model.files.contains_key(&number) => {
                model.files.remove(&number);
                model.owners.remove(&number);
                todo.gone.push(blob(number));
                todo.rights.push((blob(number), None));
                continue;
            }
            1 => new.truncate(random.below(new.len() as u64 + 1) as usize),
            // Shorter, then longer again before it is saved: only the start is still what the disk has.
            3 => {
                let kept = random.below(new.len() as u64 + 1) as usize;
                let len = random.below(largest) as usize;
                new.truncate(kept);
                new.resize(len, 0);
                // Zeros after it do not have to be told, but all the rest has.
                let mut told = change(number, &old[..kept / BLOCK * BLOCK], &new);
                told.kept = (kept / BLOCK) as u64;
                todo.changes.push(told);
                let owner = random.below(100) as u32;
                todo.rights.push((blob(number), Some(rights(owner))));
                model.owners.insert(number, owner);
                model.files.insert(number, new);
                continue;
            }
            // Zeros at the end, and maybe a hole.
            2 => new.resize(random.below(largest) as usize, 0),
            _ => {
                let at = random.below(largest) as usize;
                let size = 1 + random.below(3 * BLOCK as u64) as usize;
                let value = random.next();
                new.resize(new.len().max(at + size), 0);
                (0..size).for_each(|i| new[at + i] = (value >> (i % 8 * 8)) as u8 ^ (i >> 8) as u8);
            }
        }
        todo.changes.push(change(number, &old, &new));
        let owner = random.below(100) as u32;
        todo.rights.push((blob(number), Some(rights(owner))));
        model.owners.insert(number, owner);
        model.files.insert(number, new);
    }
    todo
}

fn content(store: &Store, id: &BlobId) -> ExofsResult<Vec<u8>> {
    let (size, _) = store.content(id).ok_or(ExofsError::BlobNotFound)?;
    let mut pages = alloc::vec![None; size.div_ceil(BLOCK as u64) as usize];
    assert_eq!(store.read(id, 0, &mut pages)?, true);
    let mut out = Vec::new();
    pages.iter().for_each(|page| out.extend_from_slice(page.as_ref().map_or(&[0; BLOCK], |page| &page[..])));
    out.truncate(size as usize);
    Ok(out)
}

/// Every point has all that there was, and nothing else.
fn is_past_like(store: &Store, model: &Model) -> bool {
    let numbers: BTreeSet<u64> = model.points.values().flat_map(|(files, _)| files.keys()).chain(model.files.keys()).copied().collect();
    store.points().iter().map(|(number, _)| number).eq(model.points.keys())
        && model.points.iter().all(|(&point, (files, owners))| {
            numbers.iter().all(|number| match (store.version(point, &blob(*number)), files.get(number)) {
                (None, None) => true,
                (Some((id, rights)), Some(bytes)) => content(store, &id).unwrap() == *bytes && rights.map(|rights| rights.uid) == owners.get(number).copied(),
                _ => false,
            })
        })
}

fn is_like(store: &Store, model: &Model) -> bool {
    let state = store.state.lock();
    let numbers: BTreeSet<_> = state.contents.keys().copied().collect();
    let owners: BTreeMap<_, _> = state.rights.iter().map(|(id, (_, rights))| (*id, rights.uid)).collect();
    drop(state);
    is_past_like(store, model)
        && numbers == model.files.keys().map(|&number| blob(number)).collect()
        && owners == model.owners.iter().map(|(&number, &owner)| (blob(number), owner)).collect()
        && model.files.iter().all(|(&number, bytes)| content(store, &blob(number)).unwrap() == *bytes)
}

/// Every block is free, or has one use.
pub(crate) fn check_blocks(store: &Store) {
    let (mut uses, contents, blocks) = {
        let state = store.state.lock();
        let Some(root) = &state.root else { return };
        let mut uses: Vec<(Run, &str)> = state.space.runs().map(|run| (run, "free")).collect();
        uses.extend(state.leaving.iter().map(|&run| (run, "leaving")));
        uses.extend(root.log.iter().map(|&run| (run, "log")));
        uses.extend(root.checkpoint.iter().flatten().map(|&run| (run, "checkpoint")));
        uses.extend(state.past.blocks().map(|(.., run)| (run, "past")));
        assert_eq!(state.past.count, state.past.blocks().map(|(.., run)| run.count).sum::<u64>());
        uses.push((Run { start: 0, count: 24 }, "roots"));
        uses.extend([64, 128, 192].map(|start| (Run { start, count: 1 }, "marks")));
        uses.push((Run { start: store.disk.blocks() - 2, count: 2 }, "tail"));
        let records: u64 = state.contents.values().map(super::engine::record_size).sum();
        assert_eq!(state.records, records + 77 * state.rights.len() as u64);
        (uses, state.contents.values().cloned().collect::<Vec<_>>(), store.disk.blocks())
    };
    let one = |place: &Place| Run { start: place.block, count: 1 };
    for content in &contents {
        for place in content.places.iter().filter(|place| place.block != 0) {
            if has_tables(content.size) {
                uses.push((one(place), "table"));
                uses.extend(store.table(*place).unwrap().iter().filter(|place| place.block != 0).map(|place| (one(place), "content")));
            } else {
                uses.push((one(place), "content"));
            }
        }
    }
    uses.sort();
    let mut next = 0;
    for (run, use_of) in uses {
        assert_eq!(run.start, next, "{use_of}");
        next = run.end();
    }
    assert_eq!(next, blocks);
}

fn new_disk(blocks: usize) -> Arc<MockBlockDevice> {
    Arc::new(MockBlockDevice::new(BLOCK as u32, blocks))
}

/// The machine starts again.
fn open(disk: &Arc<MockBlockDevice>) -> Store {
    let store = Store::open(disk.clone()).unwrap();
    assert_eq!(store.state.lock().damaged, 0);
    check_blocks(&store);
    store
}

#[test]
fn contents_of_every_size_come_back() {
    let disk = new_disk(4096);
    let mut store = open(&disk);
    let mut model = Model::default();
    let sizes = [0, 1, BLOCK, BLOCK + 1, 8 * BLOCK, 8 * BLOCK + 1, 256 * BLOCK, 256 * BLOCK + 1, 700 * BLOCK + 5, 8 * BLOCK, 300 * BLOCK, 7, 0];
    for (turn, &size) in sizes.iter().enumerate() {
        for number in 0..2 {
            let old = model.files.get(&number).cloned().unwrap_or_default();
            let new: Vec<u8> = (0..size).map(|i| (i / 7 + turn + number as usize) as u8).collect();
            store.save(&Save { changes: &[change(number, &old, &new)], ..Save::default() }).unwrap();
            model.files.insert(number, new);
        }
        assert!(is_like(&store, &model), "{size}");
        check_blocks(&store);
        store = open(&disk);
        assert!(is_like(&store, &model), "{size} after a start");
    }
    let nobody = store.read(&blob(99), 0, &mut [None]);
    assert_eq!(nobody, Ok(false));
}

#[test]
fn a_disk_made_by_the_tool_is_ready() {
    let content = |number: u64, size: usize| -> Vec<u8> { (0..size).map(|i| (i / 11 + number as usize * 7) as u8).collect() };
    let sizes = [0, 1, BLOCK, 8 * BLOCK, 8 * BLOCK + 1, 256 * BLOCK, 600 * BLOCK + 9];
    let large: Vec<usize> = (0..300).map(|i| sizes[i % 5]).chain([sizes[5], sizes[6]]).collect();
    // With a list of several blocks, contents on both sides of what is reserved, and nothing at all.
    for (blocks, sizes) in [(2300, &large[..]), (4096, &large[..]), (20_000, &large[..]), (512, &sizes[..5]), (512, &[])] {
        let model = Model { files: (0..).zip(sizes).map(|(number, &size)| (number, content(number, size))).collect(), ..Model::default() };
        let mut image = std::io::Cursor::new(alloc::vec![0xA5; blocks * BLOCK]);
        let contents: Vec<_> = model.files.iter().map(|(number, content)| (blob(*number).0, &content[..])).collect();
        exofs_mkroot::store::write_store(&mut image, blocks as u64, [3, 4], &contents).unwrap();
        let disk = new_disk(blocks);
        disk.restore_storage(image.get_ref());
        let mut store = open(&disk);
        assert!(is_like(&store, &model), "{blocks}");
        assert!(disk.take_ordered_log().is_empty(), "{blocks}: it is as if this system had written it");
        let mut after = model.clone();
        let new = content(77, 5 * BLOCK);
        store.save(&Save { changes: &[change(1, &content(1, 1), &new)], gone: &[], rights: &[] }).unwrap();
        after.files.insert(1, new);
        store = open(&disk);
        assert!(is_like(&store, &after), "{blocks}: after a save");
    }
}

#[test]
fn thousands_of_changes_and_many_starts() {
    for seed in 1..=6 {
        let mut random = Random((seed + 100 * SEEDS).wrapping_mul(0x1234_5678_9ABC_DEF1));
        let disk = new_disk(3000);
        let mut store = open(&disk);
        let mut model = Model::default();
        for turn in 0..500 {
            let mut next = model.clone();
            // Files with tables too, that do not all fit at the same time.
            let largest = [20_000, 100_000, 1_500_000][random.below(3) as usize];
            match some_changes(&mut next, &mut random, largest).save(&store) {
                Ok(()) => model = next,
                Err(error) => assert_eq!(error, ExofsError::NoSpace),
            }
            if turn % 9 == 0 {
                store.tidy().unwrap();
            }
            some_points(&store, &mut model, &mut random);
            if random.below(10) == 0 {
                store = open(&disk);
            }
            if turn % 20 == 0 {
                assert!(is_like(&store, &model), "seed {seed}, turn {turn}");
                check_blocks(&store);
            }
        }
        assert!(is_like(&open(&disk), &model));
    }
}

/// Now and then a point, that stays for some hours, and time goes by.
fn some_points(store: &Store, model: &mut Model, random: &mut Random) {
    if random.below(4) == 0 {
        model.point(store.make_point(1, 3600 * random.below(6)).unwrap());
    }
    TEST_NS.fetch_add(random.below(3000) * 1_000_000_000, Ordering::Relaxed);
    if random.below(3) == 0 {
        store.end_points().unwrap();
        model.end_points(store);
    }
}

/// All that a power cut can leave: the writes before the last flush, and any of those that follow.
fn each_cut(disk: &MockBlockDevice, image: &[u8], ops: &[OrderedOp], random: &mut Random, mut check: impl FnMut()) {
    let put = |bytes: &mut [u8], op: &OrderedOp| {
        if let OrderedOp::Write(at, data) = op {
            bytes[*at as usize * BLOCK..][..BLOCK].copy_from_slice(data);
        }
    };
    let mut sure = image.to_vec();
    let mut start = 0;
    for end in 0..=ops.len() {
        // In order, then with some of the last ones lost, whatever their order.
        for loss in 0..4 {
            let mut bytes = sure.clone();
            for (i, op) in ops[start..end].iter().enumerate() {
                let is_lost = match loss {
                    0 => false,
                    1 => i + 1 != end - start,
                    _ => random.below(2) == 0,
                };
                if !is_lost {
                    put(&mut bytes, op);
                }
            }
            disk.restore_storage(&bytes);
            check();
        }
        if matches!(ops.get(end), Some(OrderedOp::Flush)) {
            ops[start..end].iter().for_each(|op| put(&mut sure, op));
            start = end + 1;
        }
    }
}

#[test]
fn a_power_cut_leaves_all_of_a_save_or_nothing() {
    let mut random = Random(0xDEAD_BEEF_1234_5679 ^ SEEDS << 40);
    let disk = new_disk(1200);
    let mut model = Model::default();
    let (mut before, mut after) = (0, 0);
    for turn in 0..60 {
        let image = disk.snapshot_storage();
        let store = open(&disk);
        let mut next = model.clone();
        // More than one save at once now and then: the log ends in the middle of a round.
        let largest = if turn % 3 == 0 { 400_000 } else { 30_000 };
        let todo = some_changes(&mut next, &mut random, largest);
        disk.clear_ordered_log();
        if todo.save(&store).is_err() {
            disk.restore_storage(&image);
            continue;
        }
        let ops = disk.take_ordered_log();
        let done = disk.snapshot_storage();
        each_cut(&disk, &image, &ops, &mut Random(turn + 5), || {
            let store = open(&disk);
            let (is_old, is_new) = (is_like(&store, &model), is_like(&store, &next));
            assert!(is_old || is_new, "turn {turn}: a part of a save");
            before += u32::from(is_old);
            after += u32::from(is_new);
            // And the disk still works: the same thing, again.
            if is_old && !is_new {
                todo.save(&store).unwrap();
                assert!(is_like(&open(&disk), &next));
            }
        });
        disk.restore_storage(&done);
        model = next;
        // The same for a point that is made, or that is over.
        let store = open(&disk);
        disk.clear_ordered_log();
        let mut next = model.clone();
        if turn % 2 == 0 {
            next.point(store.make_point(1, 3600 * (turn % 7)).unwrap());
        } else {
            TEST_NS.fetch_add(3_600_000_000_000, Ordering::Relaxed);
            store.end_points().unwrap();
            next.end_points(&store);
        }
        let ops = disk.take_ordered_log();
        let image = core::mem::replace(&mut { done }, disk.snapshot_storage());
        let done = disk.snapshot_storage();
        each_cut(&disk, &image, &ops, &mut Random(turn + 9), || {
            let store = open(&disk);
            assert!(is_like(&store, &model) || is_like(&store, &next), "turn {turn}: a part of a point");
        });
        disk.restore_storage(&done);
        model = next;
    }
    assert!(before > 500 && after > 100, "{before} {after}");
}

#[test]
fn a_disk_that_refuses_a_write_loses_nothing() {
    let mut random = Random(0xABCD_EF01_2345_6789 ^ SEEDS << 40);
    let disk = new_disk(1200);
    let store = open(&disk);
    let mut model = Model::default();
    let mut refused = 0;
    // Saves that were refused since the last good one: the disk may have any of them.
    let mut maybe: Vec<Model> = Vec::new();
    for turn in 0..400u32 {
        let mut next = model.clone();
        let todo = some_changes(&mut next, &mut random, 60_000);
        // It stops after some writes, then the save is tried again, or not.
        disk.set_crash_after(random.below(14) as u32);
        let first = todo.save(&store);
        disk.clear_crash();
        match first {
            Ok(()) => {
                model = next;
                maybe.clear();
            }
            Err(error) => {
                refused += 1;
                maybe.push(next.clone());
                assert!(matches!(error, ExofsError::IoError | ExofsError::NvmeFlushFailed | ExofsError::NoSpace), "turn {turn}: {error:?}");
                assert!(is_like(&store, &model), "turn {turn}");
                // The power goes now: the disk may have the save or not.
                let image = disk.snapshot_storage();
                let started = open(&disk);
                assert!(is_like(&started, &model) || maybe.iter().any(|maybe| is_like(&started, maybe)), "turn {turn}: after a start");
                disk.restore_storage(&image);
                if turn % 3 != 0 && todo.save(&store).is_ok() {
                    model = next;
                    maybe.clear();
                }
            }
        }
        check_blocks(&store);
        assert!(is_like(&store, &model), "turn {turn}");
    }
    assert!(refused > 100, "{refused}");
    assert!(is_like(&store, &model));
    let state = store.state.lock();
    assert!(state.leaving.is_empty() || state.is_in_doubt);
}

fn many_files(disk: &Arc<MockBlockDevice>, count: u64) -> (Store, Model) {
    let store = open(disk);
    let mut model = Model::default();
    let changes: Vec<Change> = (0..count).map(|number| change(number, &[], &number.to_le_bytes())).collect();
    let rights: Vec<_> = (0..count).map(|number| (blob(number), Some(rights(number as u32)))).collect();
    store.save(&Save { changes: &changes, rights: &rights, ..Save::default() }).unwrap();
    model.files.extend((0..count).map(|number| (number, number.to_le_bytes().to_vec())));
    model.owners.extend((0..count).map(|number| (number, number as u32)));
    (store, model)
}

/// The former store had room for 8,190 contents, whatever the disk, and wrote its whole list at each save.
#[test]
fn a_small_save_is_small_whatever_the_disk_has() {
    const FILES: u64 = 30_000;
    let disk = new_disk(48 << 10);
    let (store, mut model) = many_files(&disk, FILES);
    let store2 = open(&disk);
    assert!(is_like(&store2, &model));
    let large = alloc::vec![7u8; 2000 * BLOCK];
    store.save(&Save { changes: &[change(5, &model.files[&5], &large)], ..Save::default() }).unwrap();
    let mut changed = large.clone();
    changed[1234 * BLOCK] = 8;
    disk.clear_ordered_log();
    store.save(&Save { changes: &[change(5, &large, &changed)], ..Save::default() }).unwrap();
    let ops = disk.take_ordered_log();
    // The block, its table, and the two copies of the log.
    assert_eq!(ops.iter().filter(|op| matches!(op, OrderedOp::Write(..))).count(), 4);
    assert_eq!(ops.iter().filter(|op| matches!(op, OrderedOp::Flush)).count(), 2);
    model.files.insert(5, changed);
    assert!(is_like(&open(&disk), &model));
}

fn open_unchecked(disk: &Arc<MockBlockDevice>) -> Store {
    Store::open(disk.clone()).unwrap()
}

/// A disk that is full says so before it writes, and room comes back when something is removed.
#[test]
fn a_full_disk_still_saves_what_frees_it() {
    let disk = new_disk(1024);
    let store = open(&disk);
    let mut model = Model::default();
    let bytes = |number: u64| alloc::vec![number as u8 + 1; 40 * BLOCK];
    let mut number = 0;
    loop {
        let todo = Todo { changes: alloc::vec![change(number, &[], &bytes(number))], ..Todo::default() };
        match todo.save(&store) {
            Ok(()) => model.files.insert(number, bytes(number)),
            Err(error) => {
                assert_eq!(error, ExofsError::NoSpace);
                break;
            }
        };
        number += 1;
    }
    assert!((15..25).contains(&number), "{number}");
    for turn in 0..200 {
        // The log goes round many times while the disk is full.
        let victim = turn % number;
        store.save(&Save { gone: &[blob(victim)], ..Save::default() }).unwrap();
        let todo = Todo { changes: alloc::vec![change(victim, &[], &bytes(victim))], ..Todo::default() };
        todo.save(&store).unwrap();
    }
    check_blocks(&store);
    assert!(is_like(&open(&disk), &model));
}

/// The disk of a virtual machine that was made larger.
#[test]
fn a_larger_disk_has_more_room() {
    let disk = new_disk(1024);
    let (store, mut model) = many_files(&disk, 50);
    let free = store.state.lock().space.free();
    let mut bytes = disk.snapshot_storage();
    bytes.resize(4096 * BLOCK, 0xEE);
    let larger = new_disk(4096);
    larger.restore_storage(&bytes);
    for _ in 0..2 {
        let store = open(&larger);
        assert!(is_like(&store, &model));
        assert!(store.state.lock().space.free() > free + 2500);
        let old = model.files.get(&1).cloned().unwrap_or_default();
        let new = alloc::vec![9; old.len() + 1500 * BLOCK];
        store.save(&Save { changes: &[change(1, &old, &new)], ..Save::default() }).unwrap();
        model.files.insert(1, new);
        assert!(is_like(&open(&larger), &model));
        larger.restore_storage(&bytes);
        model.files.insert(1, 1u64.to_le_bytes().to_vec());
    }
    // A smaller one lacks a part of the contents.
    let smaller = new_disk(1000);
    smaller.restore_storage(&bytes[..1000 * BLOCK]);
    assert_eq!(Store::open(smaller).err(), Some(ExofsError::InvalidSize));
}

/// The roots are at the start of the disk, where a scratch or another system does the most harm.
#[test]
fn a_disk_without_its_roots_is_found_again() {
    let disk = new_disk(6000);
    let (store, model) = many_files(&disk, 400);
    // Something since the last checkpoint, that only the log has.
    let mut model = model;
    let new = alloc::vec![9; 50_000];
    store.save(&Save { changes: &[change(7, &model.files[&7], &new)], ..Save::default() }).unwrap();
    model.files.insert(7, new);
    let newest = store.state.lock().root.as_ref().unwrap().generation;
    let bytes = disk.snapshot_storage();
    let start_with = |damage: &dyn Fn(&mut Vec<u8>)| {
        let mut bytes = bytes.clone();
        damage(&mut bytes);
        disk.restore_storage(&bytes);
        Store::open(disk.clone())
    };
    let fill = |bytes: &mut Vec<u8>, blocks: core::ops::Range<usize>, value: u8| bytes[blocks.start * BLOCK..blocks.end * BLOCK].fill(value);
    let attacks: [&dyn Fn(&mut Vec<u8>); 5] = [
        // The last root alone: the one before it is good, and too old.
        &|bytes| super::load::root_place(newest).iter().for_each(|&place| bytes[place as usize * BLOCK + 40] ^= 1),
        &|bytes| super::load::root_place(newest).iter().for_each(|&place| fill(bytes, place as usize..place as usize + 1, 0)),
        &|bytes| fill(bytes, 0..24, 0),
        &|bytes| fill(bytes, 0..24, 0xA5),
        // And everything that says what this disk is.
        &|bytes| {
            fill(bytes, 0..24, 0xA5);
            [64, 128].iter().for_each(|&mark| fill(bytes, mark..mark + 1, 0));
        },
    ];
    for (i, damage) in attacks.iter().enumerate() {
        let store = start_with(damage).unwrap_or_else(|error| panic!("attack {i}: {error:?}"));
        assert!(is_like(&store, &model), "attack {i}");
        check_blocks(&store);
        // It goes on as before, and the next start has nothing to look for.
        store.save(&Save { gone: &[blob(3)], rights: &[(blob(3), None)], ..Save::default() }).unwrap();
        let mut next = model.clone();
        next.files.remove(&3);
        next.owners.remove(&3);
        assert!(is_like(&open(&disk), &next), "attack {i}");
    }
}

/// A disk that was never used says what it will have, and loses nothing if the power goes during its first save.
#[test]
fn a_new_disk_has_its_room_before_its_first_save() {
    let disk = new_disk(2000);
    let store = open(&disk);
    let told = store.room();
    assert!(told.total == 2000 && told.free > 1900, "{told:?}");
    let model = Model { files: BTreeMap::from([(1, alloc::vec![1; 9000])]), ..Model::default() };
    let blank = disk.snapshot_storage();
    disk.clear_ordered_log();
    store.save(&Save { changes: &[change(1, &[], &model.files[&1])], ..Save::default() }).unwrap();
    assert!(store.room().free + 16 > told.free, "{told:?} {:?}", store.room());
    let ops = disk.take_ordered_log();
    each_cut(&disk, &blank, &ops, &mut Random(77), || {
        let store = open(&disk);
        assert!(is_like(&store, &Model::default()) || is_like(&store, &model));
        store.save(&Save { changes: &[change(1, &[], &model.files[&1])], ..Save::default() }).unwrap();
        assert!(is_like(&open(&disk), &model));
    });
}

/// A program writes in its own file what a root would be. It is never taken for one.
#[test]
fn a_file_that_looks_like_a_root_is_only_a_file() {
    let disk = new_disk(3000);
    let (store, mut model) = many_files(&disk, 20);
    let mine = store.state.lock().root.clone().unwrap();
    // The worst case: it has guessed where its file goes, and all that a root says except the secret.
    let place = store.state.lock().space.runs().next().unwrap().start;
    let forged = |secret| {
        let run = Run { start: place, count: 2 };
        let root = super::format::Root { generation: 1 << 40, checkpoint: [alloc::vec![run], alloc::vec![run]], checkpoint_blocks: 2, secret, ..mine.clone() };
        let mut content = root.write().unwrap();
        let mut batch = super::format::new_batch();
        super::format::seal_checkpoint(&mut batch, 1 << 40, 1).unwrap();
        content.extend_from_slice(&batch);
        content
    };
    let content = forged([5, 6]);
    model.files.insert(100, content.clone());
    let all = (place..place + 200).step_by(2).count() as u64;
    for number in 100..100 + all {
        store.save(&Save { changes: &[change(number, &[], &content)], ..Save::default() }).unwrap();
        model.files.insert(number, content.clone());
    }
    let mut bytes = disk.snapshot_storage();
    bytes[8 * BLOCK..24 * BLOCK].fill(0);
    disk.restore_storage(&bytes);
    assert!(is_like(&Store::open(disk.clone()).unwrap(), &model));
    // Nothing says which secret is the good one: this disk is left as it is.
    disk.restore_storage(&bytes);
    for mark in [64, 128, 192] {
        disk.change(mark, |bytes| bytes[80] ^= 1);
    }
    let before = disk.snapshot_storage();
    assert!(Store::open(disk.clone()).is_err());
    assert!(disk.snapshot_storage() == before);
}

/// What a program can do to lose what a point has: write, shorten, remove, all of it, again and again, and set every clock that
/// it can reach. Only the time that goes by for the store ends a point.
#[test]
fn nothing_but_time_ends_a_point() {
    const HOUR_NS: u64 = 3_600_000_000_000;
    let disk = new_disk(4096);
    let (mut store, mut model) = many_files(&disk, 40);
    let large = alloc::vec![9u8; 300 * BLOCK];
    store.save(&Save { changes: &[change(3, &model.files[&3], &large)], ..Save::default() }).unwrap();
    model.files.insert(3, large.clone());
    model.point(store.make_point(1_800_000_000, 24 * 3600).unwrap());
    let point = model.points[&1].clone();
    // Nothing new: no other point.
    assert_eq!(store.make_point(1_800_000_001, 1), Ok(None));
    for turn in 0..30u8 {
        let mut spoilt = large.clone();
        spoilt.iter_mut().for_each(|byte| *byte ^= turn + 1);
        let old = model.files.get(&3).cloned().unwrap_or_default();
        store.save(&Save { changes: &[change(3, &old, &spoilt)], ..Save::default() }).unwrap();
        model.files.insert(3, spoilt);
        if turn == 20 {
            let all: Vec<BlobId> = model.files.keys().map(|&number| blob(number)).collect();
            let rights: Vec<_> = all.iter().map(|&id| (id, None)).collect();
            store.save(&Save { gone: &all, rights: &rights, ..Save::default() }).unwrap();
            (model.files, model.owners) = Default::default();
        }
        assert_eq!(store.end_points(), Ok(0));
        // As much as it was: what comes after the point is not kept.
        assert!(store.kept_blocks() < 400, "{}", store.kept_blocks());
        if turn % 7 == 0 {
            store = open(&disk);
        }
        assert!(is_like(&store, &model), "turn {turn}");
        check_blocks(&store);
    }
    assert_eq!(model.points[&1], point);
    // The machine was off: this does not count.
    TEST_NS.fetch_add(23 * HOUR_NS, Ordering::Relaxed);
    assert_eq!(store.end_points(), Ok(0));
    store.tidy_now().unwrap();
    TEST_NS.fetch_add(1000 * HOUR_NS, Ordering::Relaxed);
    let store = open(&disk);
    assert_eq!((store.end_points(), store.points().len()), (Ok(0), 1));
    assert!(is_like(&store, &model));
    TEST_NS.fetch_add(HOUR_NS, Ordering::Relaxed);
    assert_eq!((store.end_points(), store.kept_blocks()), (Ok(1), 0));
    assert_eq!(store.version(1, &blob(3)), None);
    model.points.clear();
    check_blocks(&store);
    assert!(is_like(&open(&disk), &model));
}
