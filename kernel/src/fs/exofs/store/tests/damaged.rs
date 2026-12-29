//! Attacks on what the disk or the memory says: blocks that are damaged, in one copy or in both, and what the kernel knows of the
//! disk. What can be read is right, and the rest is told to be lost.

use alloc::vec::Vec;

use super::super::engine::{Change, Save, Store, nth};
use super::super::format::{Run, BLOCK, PLACES_AT_ONCE, TABLE};
use super::super::page::Page;
use super::super::load::root_place;
use super::{blob, change, check_blocks, content, is_like, many_files, new_disk, open, open_unchecked, some_changes, Random};
use crate::fs::exofs::core::ExofsError;
use crate::fs::exofs::tests::support::FailMode;


#[test]
fn one_damaged_copy_changes_nothing() {
    let disk = new_disk(2048);
    let (store, mut model) = many_files(&disk, 300);
    // Some of it in the log.
    for number in 0..20 {
        let old = model.files[&number].clone();
        store.save(&Save { changes: &[change(number, &old, b"new")], ..Save::default() }).unwrap();
        model.files.insert(number, b"new".to_vec());
    }
    let root = store.state.lock().root.clone().unwrap();
    let image = disk.snapshot_storage();
    let places = root_place(root.generation);
    let first: Vec<u64> = [places[0]].into_iter().chain(root.log[0].start..root.log[0].end())
        .chain(root.checkpoint[0].iter().flat_map(|run| run.start..run.end())).collect();
    let second: Vec<u64> = [places[1]].into_iter().chain(root.log[1].start..root.log[1].end())
        .chain(root.checkpoint[1].iter().flat_map(|run| run.start..run.end())).collect();
    for copy in [&first, &second] {
        for damage in 0..3 {
            for (i, &block) in copy.iter().enumerate() {
                match damage {
                    // One bit, one block out of two, or all of them.
                    0 if i % 7 == 3 => disk.change(block, |bytes| bytes[100 + i % 50] ^= 4),
                    1 if i % 2 == 0 => disk.change(block, |bytes| bytes.fill(0xA5)),
                    2 => disk.inject_failure(block, 1, FailMode::FailRead),
                    _ => {}
                }
            }
            assert!(is_like(&open(&disk), &model));
            disk.clear_failures();
            disk.restore_storage(&image);
        }
    }
}

#[test]
fn what_is_lost_with_both_copies_is_the_only_loss() {
    let disk = new_disk(2048);
    let (store, model) = many_files(&disk, 500);
    let root = store.state.lock().root.clone().unwrap();
    let place = |copy: &[Run]| nth(copy, 1).unwrap();
    root.checkpoint.iter().for_each(|copy| disk.change(place(copy), |bytes| bytes.fill(0)));
    let store = Store::open(disk.clone()).unwrap();
    check_blocks(&store);
    let found = store.state.lock().contents.len();
    assert!((400..500).contains(&found) && store.state.lock().damaged != 0, "{found}");
    let good = model.files.iter().filter(|(number, bytes)| content(&store, &blob(**number)).is_ok_and(|found| found == **bytes)).count();
    assert_eq!(good, found);
    // The next save puts everything right.
    store.save(&Save { changes: &[change(1000, &[], b"after")], ..Save::default() }).unwrap();
    assert_eq!(content(&open(&disk), &blob(1000)).unwrap(), b"after");
}

/// A content of `parts` MiB that only has its first block in each of them, `value` everywhere in it.
fn sparse(number: u64, parts: u64, value: u8) -> Change {
    let blocks = (0..parts).map(|part| (part * TABLE as u64, Some(Page::with(None, 0, &[value; BLOCK]).unwrap()))).collect();
    Change { blob: blob(number), size: parts * (TABLE * BLOCK) as u64, kept: 0, blocks, is_file: true }
}

/// The places of a very large content are in several records. When some of them are lost, what they said must not be taken for
/// zeros.
#[test]
fn a_lost_part_of_a_large_content_is_not_zeros() {
    const PARTS: u64 = 3 * PLACES_AT_ONCE as u64 - 1;
    // Most of it is never touched.
    let disk = new_disk(PARTS as usize * TABLE + 100);
    let store = open_unchecked(&disk);
    store.save(&Save { changes: &[sparse(1, PARTS, 7), change(2, &[], b"small")], ..Save::default() }).unwrap();
    // The past has the same.
    store.make_point(1, 1 << 40).unwrap().unwrap();
    store.save(&Save { changes: &[sparse(1, PARTS, 8)], ..Save::default() }).unwrap();
    store.tidy_now().unwrap();
    let root = store.state.lock().root.clone().unwrap();
    // How much of it can be read, now and as the point sees it.
    let look = |store: &Store| {
        [(blob(1), 8), (store.version(1, &blob(1)).map_or(blob(99), |(id, _)| id), 7)].map(|(id, value)| {
            let is_good = |&part: &u64| {
                let mut page = [None];
                match store.read(&id, part * TABLE as u64, &mut page) {
                    Ok(true) => assert_eq!(page[0].as_ref().map(|page| page[0]), Some(value), "part {part}"),
                    Ok(false) => {}
                    Err(error) => assert_eq!(error, ExofsError::ChecksumMismatch),
                }
                page[0].is_some()
            };
            (0..PARTS).filter(is_good).count() as u64
        })
    };
    assert_eq!(look(&open_unchecked(&disk)), [PARTS; 2]);
    let spoil = |index: u64| root.checkpoint.iter().for_each(|copy| disk.change(nth(copy, index).unwrap(), |bytes| bytes[1000] ^= 1));
    let mut lost = [0; 2];
    for index in 1..root.checkpoint_blocks {
        spoil(index);
        for (lost, good) in lost.iter_mut().zip(look(&open_unchecked(&disk))) {
            *lost += u64::from(good < PARTS);
            // The first one names the points.
            assert!(good >= PARTS / 3 || index == 1, "block {index}: {good}");
        }
        spoil(index);
    }
    // Each of the records that has some of the places.
    assert_eq!(lost, [4, 5]);
    // And it stays so once all is written again.
    spoil(3);
    let store = open_unchecked(&disk);
    let before = look(&store);
    store.save(&Save { changes: &[change(3, &[], b"after")], ..Save::default() }).unwrap();
    check_blocks(&store);
    let after = open_unchecked(&disk);
    assert!(after.damaged() == 0 && look(&after) == before && before != [PARTS; 2], "{before:?}");
}

/// What the points keep that can still be read stays what it was, whatever is written once some records are lost.
#[test]
fn what_the_points_keep_is_not_free_once_records_are_lost() {
    let disk = new_disk(2048);
    let (store, mut model) = many_files(&disk, 150);
    let mut random = Random(5);
    for _ in 0..4 {
        for _ in 0..5 {
            some_changes(&mut model, &mut random, 30 * BLOCK as u64).save(&store).unwrap();
        }
        model.point(store.make_point(1, 1 << 40).unwrap());
    }
    some_changes(&mut model, &mut random, 30 * BLOCK as u64).save(&store).unwrap();
    store.tidy_now().unwrap();
    let root = store.state.lock().root.clone().unwrap();
    let image = disk.snapshot_storage();
    let (mut found, mut all) = (0, 0);
    for index in 1..root.checkpoint_blocks {
        for copy in &root.checkpoint {
            disk.change(nth(copy, index).unwrap(), |bytes| bytes[1000] ^= 1);
        }
        let store = open_unchecked(&disk);
        check_blocks(&store);
        // As much as the disk can have.
        for number in 1000.. {
            let bytes = alloc::vec![number as u8; 40 * BLOCK];
            if store.save(&Save { changes: &[change(number, &[], &bytes)], ..Save::default() }).is_err() {
                break;
            }
        }
        let store = open(&disk);
        for (&point, (files, _)) in &model.points {
            for (&number, bytes) in files {
                all += 1;
                if let Some((id, _)) = store.version(point, &blob(number)) {
                    assert!(content(&store, &id).is_ok_and(|found| found == *bytes), "block {index}, point {point}, file {number}");
                    found += 1;
                }
            }
        }
        // And all of it goes with the points, whose dates are not all known any more.
        disk.restore_storage(&image);
    }
    assert!(found > all / 2, "{found} of {all}");
}

#[test]
fn a_wrong_block_is_never_given_for_a_good_one() {
    let disk = new_disk(2048);
    let store = open(&disk);
    let bytes: Vec<u8> = (0..600 * BLOCK).map(|i| (i / 5) as u8).collect();
    store.save(&Save { changes: &[change(1, &[], &bytes)], ..Save::default() }).unwrap();
    let place = store.state.lock().contents.get(&blob(1)).unwrap().places[1];
    let block = store.table(place).unwrap()[10].block;
    disk.change(block, |bytes| bytes[4000] ^= 1);
    let store = open(&disk);
    let mut pages = alloc::vec![None; 600];
    assert_eq!(store.read(&blob(1), 256 + 10, &mut pages[..1]), Err(ExofsError::ChecksumMismatch));
    // The blocks around are good.
    assert_eq!(store.read(&blob(1), 0, &mut pages[..266]), Ok(true));
    assert_eq!(store.read(&blob(1), 267, &mut pages[267..]), Ok(true));
    assert_eq!(pages[599].as_ref().unwrap()[..], bytes[599 * BLOCK..]);
    // And a damaged table.
    disk.change(place.block, |bytes| bytes[0] ^= 1);
    assert_eq!(open_unchecked(&disk).read(&blob(1), 300, &mut pages[..1]), Err(ExofsError::ChecksumMismatch));
}

/// What the kernel knows of the disk is damaged in memory. The disk is right: it is read again, and nobody sees anything.
#[test]
fn a_save_does_without_what_was_damaged_in_memory() {
    let disk = new_disk(2048);
    let (store, mut model) = many_files(&disk, 60);
    let mut random = Random(11);
    for turn in 0..12 {
        some_changes(&mut model, &mut random, 30 * BLOCK as u64).save(&store).unwrap();
        store.state.lock().space.damage(turn);
        some_changes(&mut model, &mut random, 30 * BLOCK as u64).save(&store).unwrap();
        check_blocks(&store);
        assert!(is_like(&store, &model) && is_like(&open(&disk), &model), "turn {turn}");
    }
}

/// A program reads what the disk has, and what the kernel knows of the disk is damaged in memory: it gets its bytes. Not each time if it
/// is the disk that is damaged: that would read all of it for each block.
#[test]
fn a_read_does_without_what_was_damaged_in_memory() {
    let disk = new_disk(4096);
    let store = open(&disk);
    let bytes: Vec<u8> = (0..600 * BLOCK).map(|i| (i / 5) as u8).collect();
    store.save(&Save { changes: &[change(1, &[], &bytes), change(2, &[], b"other")], ..Save::default() }).unwrap();
    for _ in 0..3 {
        store.state.lock().tables.damage();
        assert_eq!(content(&store, &blob(1)).unwrap(), bytes);
    }
    // And a save does not write what a damaged table says.
    store.state.lock().tables.damage();
    let mut after = bytes.clone();
    after[5 * BLOCK] ^= 1;
    store.save(&Save { changes: &[change(1, &bytes, &after)], ..Save::default() }).unwrap();
    assert_eq!(content(&open(&disk), &blob(1)).unwrap(), after);
    let damage = |number, bit: u32| store.state.lock().contents.get_mut(&blob(number)).unwrap().places[0].block ^= 1 << bit;
    damage(2, 1);
    assert_eq!(content(&store, &blob(2)).unwrap(), b"other");
    // Again within a minute: this time, nobody reads all of it.
    damage(2, 1);
    assert_eq!(content(&store, &blob(2)), Err(ExofsError::ChecksumMismatch));
    assert_eq!(content(&store, &blob(1)).unwrap(), after);
}

/// The table of a large content is damaged: the content can be removed, or made again, and nobody else has to wait for it.
#[test]
fn a_damaged_table_does_not_stop_the_saves() {
    let disk = new_disk(4096);
    let store = open(&disk);
    let bytes: Vec<u8> = (0..600 * BLOCK).map(|i| (i / 5) as u8).collect();
    store.save(&Save { changes: &[change(1, &[], &bytes), change(2, &[], b"other")], ..Save::default() }).unwrap();
    let place = store.state.lock().contents.get(&blob(1)).unwrap().places[1];
    disk.change(place.block, |bytes| bytes[0] ^= 1);
    let image = disk.snapshot_storage();
    let whole = Change { kept: 0, ..change(1, &[], &bytes) };
    let (none, short) = (Change { kept: 0, ..change(1, &[], &[]) }, change(1, &bytes, &bytes[..100 * BLOCK]));
    let cases = [(None, None), (Some(whole), Some(&bytes[..])), (Some(none), Some(&[][..])), (Some(short), Some(&bytes[..100 * BLOCK]))];
    for (what, (own, expected)) in cases.into_iter().enumerate() {
        disk.restore_storage(&image);
        let store = open_unchecked(&disk);
        let gone = if own.is_none() { alloc::vec![blob(1)] } else { Vec::new() };
        let changes: Vec<Change> = own.into_iter().chain([change(2, b"other", b"after")]).collect();
        assert_eq!(store.save(&Save { changes: &changes, gone: &gone, ..Save::default() }), Ok(()), "{what}");
        let store = open(&disk);
        assert_eq!(content(&store, &blob(2)).unwrap(), b"after");
        assert_eq!(content(&store, &blob(1)).ok().as_deref(), expected, "{what}");
        store.save(&Save { changes: &[change(3, &[], b"new")], ..Save::default() }).unwrap();
    }
}
