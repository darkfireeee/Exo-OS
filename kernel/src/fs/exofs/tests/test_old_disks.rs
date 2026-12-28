//! Disks that an earlier system has written: their files stay, whatever happens while they are converted.

use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;

use super::crash::{assert_store_accounting, reset_ram_state, run_crash_matrix, setup_disk, simulate_reboot, teardown};
use super::support::{FailMode, MockBlockDevice, OrderedOp};
use crate::fs::exofs::cache::blob_cache::BLOB_CACHE;
use crate::fs::exofs::core::blob_id::crc32c::crc32c_update;
use crate::fs::exofs::core::{BlobId, ExofsError, ObjectId};
use crate::fs::exofs::path::path_index::PathIndex;
use crate::fs::exofs::recovery::boot_recovery::boot_recovery_sequence;
use crate::fs::exofs::store;
use crate::fs::exofs::syscall::attributes::{self, encode_record, Attributes, FileTime};
use crate::fs::exofs::syscall::saving::save_changes;
use crate::fs::exofs::syscall::{blob_load, blob_names};
use crate::syscall::fs_bridge::path_ops::resolution::path_entry;
use crate::syscall::fs_bridge::{fs_bridge_init, fs_unlink};

const BS: usize = 4096;
const PID: u32 = 7;
const FOLDER: u8 = 0;
const FILE: u8 = 1;

fn blob(path: &str) -> BlobId {
    BlobId::from_bytes_blake3(path.as_bytes())
}

fn bytes(tag: u8, len: usize) -> Vec<u8> {
    (0..len).map(|i| (i as u8).wrapping_mul(tag | 1) ^ (i >> 8) as u8 ^ tag).collect()
}

/// One content of an old list: where it is, and the checksum that the list says.
#[derive(Clone)]
struct Entry {
    blob: BlobId,
    start: u64,
    size: u64,
    sum: u32,
}

/// A disk of the system before the store.
struct Old {
    image: Vec<u8>,
    entries: Vec<Entry>,
    next: u64,
}

impl Old {
    fn new(blocks: usize) -> Self {
        Self { image: vec![0; blocks * BS], entries: Vec::new(), next: if blocks > 2050 { 2048 } else { 192 } }
    }

    fn put(&mut self, blob: BlobId, content: &[u8]) {
        let start = self.next;
        self.next += content.len().div_ceil(BS) as u64;
        self.put_at(blob, content, start);
    }

    fn put_at(&mut self, blob: BlobId, content: &[u8], start: u64) {
        let at = start as usize * BS;
        self.image[at..at + content.len()].copy_from_slice(content);
        let sum = match crc32c_update(0, content) {
            _ if content.is_empty() => 0,
            0 => u32::MAX,
            sum => sum,
        };
        self.entries.push(Entry { blob, start, size: content.len() as u64, sum });
    }

    fn folder(&mut self, path: &str, names: &[(&str, BlobId, u8)]) {
        let mut list = PathIndex::new(ObjectId([0; 32]));
        names.iter().for_each(|(name, blob, kind)| list.insert(name.as_bytes(), ObjectId(blob.0), *kind).unwrap());
        self.put(if path == "/" { blob_names::ROOT } else { blob(path) }, &list.serialize().unwrap());
    }

    fn rights(&mut self, all: &[(BlobId, Attributes)]) {
        let sorted: BTreeMap<_, _> = all.iter().copied().collect();
        let mut list = b"EXOATTR1".to_vec();
        sorted.iter().for_each(|(blob, rights)| encode_record(&mut list, blob, rights));
        self.put(attributes::old_list_blob(), &list);
    }

    fn list(&self, version: u16, age: u64) -> Vec<u8> {
        let header = if version == 1 { 32 } else { 72 };
        let mut out = vec![0; header];
        out[..4].copy_from_slice(&0x4558_4F49u32.to_le_bytes());
        out[4..6].copy_from_slice(&version.to_le_bytes());
        out[16..20].copy_from_slice(&(self.entries.len() as u32).to_le_bytes());
        // One run of free blocks.
        out[20..24].copy_from_slice(&1u32.to_le_bytes());
        for entry in &self.entries {
            out.extend_from_slice(&entry.blob.0);
            [entry.start, entry.size.div_ceil(BS as u64), entry.size].iter().for_each(|number| out.extend_from_slice(&number.to_le_bytes()));
            out.extend_from_slice(&(BS as u32).to_le_bytes());
            out.extend_from_slice(&if version == 1 { 0 } else { entry.sum }.to_le_bytes());
        }
        out.extend_from_slice(&[0; 16]);
        if version == 1 {
            out[8..16].copy_from_slice(&self.next.to_le_bytes());
        } else {
            let size = out.len() as u64;
            out[8..16].copy_from_slice(&age.to_le_bytes());
            out[24..32].copy_from_slice(&self.next.to_le_bytes());
            out[32..40].copy_from_slice(&size.to_le_bytes());
            let mut hasher = blake3::Hasher::new();
            hasher.update(&out[..40]).update(&out[72..]);
            out[40..72].copy_from_slice(hasher.finalize().as_bytes());
        }
        out
    }

    /// The disk, with both copies of the list: the second one is older and has nothing.
    fn finish(&self) -> Vec<u8> {
        let mut image = self.image.clone();
        let second = if image.len() / BS - 2 > 0x301 { 192 } else { 128 };
        let empty = Self { image: Vec::new(), entries: Vec::new(), next: self.next }.list(2, 1);
        for (block, list) in [(64, self.list(2, 2)), (second, empty)] {
            image[block * BS..][..list.len()].copy_from_slice(&list);
        }
        image
    }
}

fn rights(mode: u32, uid: u32) -> Attributes {
    let time = |seconds| FileTime { seconds, nanoseconds: 77 };
    Attributes { mode, uid, gid: 100, label: 0, accessed: time(1000), modified: time(2000), more_names: 0 }
}

const LARGE: usize = 300 * BS + 123;

/// Folders, files of every kind of size, one with two names, one that was removed while it was open, rights.
fn old_disk() -> Old {
    let mut old = Old::new(4096);
    old.folder("/", &[("d", blob("/d"), FOLDER), ("a", blob("/a"), FILE), ("empty", blob("/empty"), FILE), ("large", blob("/large"), FILE)]);
    old.folder("/d", &[("b", blob("/d/b"), FILE), ("second", blob("/a"), FILE), ("sub", blob("/d/sub"), FOLDER)]);
    old.folder("/d/sub", &[("whole", blob("/d/sub/whole"), FILE)]);
    old.put(blob("/a"), &bytes(1, 5000));
    old.put(blob("/d/b"), &bytes(2, 100));
    old.put(blob("/empty"), &[]);
    old.put(blob("/large"), &bytes(3, LARGE));
    old.put(blob("/d/sub/whole"), &bytes(4, 2 * BS));
    // What was after the end of a file on its last block was never told to anybody.
    let last = old.entries.iter().find(|entry| entry.blob == blob("/d/b")).unwrap().start as usize;
    old.image[last * BS + 100..(last + 1) * BS].fill(0xCC);
    old.put(blob("/removed"), &bytes(9, 3 * BS));
    old.put(BlobId::from_bytes_blake3(b"exofs:waiting-removals"), &blob("/removed").0);
    old.rights(&[(blob("/a"), rights(0o100_600, 1000)), (blob("/large"), rights(0o100_640, 1001)), (blob("/gone"), rights(0o100_777, 5))]);
    old
}

fn start_with(image: &[u8]) -> Arc<MockBlockDevice> {
    let disk = setup_disk(BS as u32, image.len() / BS);
    // SAFETY: the tests that use the bridge take their turns.
    unsafe { fs_bridge_init() };
    // What the bridge has asked for was on a blank disk.
    reset_ram_state();
    disk.restore_storage(image);
    disk
}

fn read(path: &str) -> Option<Vec<u8>> {
    blob_load::content(&path_entry(path.as_bytes()).ok()?.0).unwrap_or_else(|error| panic!("{path}: {error:?}"))
}

/// All of `old_disk`, as a program sees it.
fn check_all(when: &str) {
    let files = [("/a", bytes(1, 5000)), ("/d/second", bytes(1, 5000)), ("/d/b", bytes(2, 100)), ("/empty", vec![]), ("/large", bytes(3, LARGE)), ("/d/sub/whole", bytes(4, 2 * BS))];
    for (path, content) in files {
        assert!(read(path) == Some(content), "{when}: {path}");
    }
    let about = |path: &str| attributes::get(&blob(path)).unwrap_or_default();
    assert_eq!((about("/a").mode, about("/a").uid, about("/a").modified.seconds), (0o100_600, 1000, 2000), "{when}");
    assert_eq!((about("/large").mode, about("/d/b").mode), (0o100_640, 0), "{when}");
    assert_eq!(["/a", "/d/b", "/d"].map(|path| attributes::names(&blob(path))), [Some(2), Some(1), Some(1)], "{when}");
}

#[test]
fn an_old_disk_keeps_everything_that_has_a_name() {
    let old = old_disk();
    let disk = start_with(&old.finish());
    boot_recovery_sequence().unwrap();
    check_all("converted");
    assert_store_accounting();
    let store = store::mounted().unwrap().unwrap();
    assert_eq!(store.room().contents, 8, "three folders and five files");
    assert!(!store.has(&blob("/removed")) && attributes::get(&blob("/gone")).is_none());
    // The files are where they were: only the lists, and the ends of files, are written.
    assert_eq!(store.first_block(&blob("/d/sub/whole")), Some(old.entries.iter().find(|entry| entry.blob == blob("/d/sub/whole")).unwrap().start));
    drop(store);
    // One of its two names, then the other one.
    fs_unlink(b"/a", PID).unwrap();
    save_changes().unwrap();
    assert_eq!(read("/d/second"), Some(bytes(1, 5000)));
    // Once only.
    disk.clear_ordered_log();
    simulate_reboot();
    assert!(disk.take_ordered_log().is_empty(), "nothing to convert any more");
    assert_eq!(read("/d/second"), Some(bytes(1, 5000)));
    fs_unlink(b"/d/second", PID).unwrap();
    save_changes().unwrap();
    assert_eq!(store::has(&blob("/a")), Ok(false));
    assert_store_accounting();
    // The system before this one takes it for the disk of another one, and leaves it alone.
    let image = disk.snapshot_storage();
    for list in [64, 128, 192] {
        assert_eq!((&image[list * BS..][..4], &image[list * BS + 4..][..2]), (&b"IOXE"[..], &3u16.to_le_bytes()[..]));
    }
    teardown();
}

/// The power goes at any moment of the conversion, and again while the next start converts what is left.
#[test]
fn a_power_cut_while_an_old_disk_is_converted_loses_nothing() {
    let image = old_disk().finish();
    let disk = start_with(&image);
    disk.clear_ordered_log();
    boot_recovery_sequence().unwrap();
    let ops = disk.take_ordered_log();
    let places: Vec<i64> = ops.iter().map(|op| if let OrderedOp::Write(lba, _) = op { *lba as i64 } else { -1 }).collect();
    assert!(places.len() > 15, "{places:?}");
    let mut turns = 0u32;
    run_crash_matrix(&disk, &image, &ops, BS, |model| {
        check_all(model);
        turns += 1;
        if turns % 7 == 0 {
            // It is a disk like any other one.
            BLOB_CACHE.insert_dirty(blob("/a"), bytes(77, 9000)).unwrap();
            save_changes().unwrap();
            assert_store_accounting();
            simulate_reboot();
            assert_eq!(read("/d/second"), Some(bytes(77, 9000)), "{model}");
        }
    });
    teardown();
}

/// A disk that refuses a write or a flush: nothing has changed for the old system, and the next start does it.
#[test]
fn a_disk_that_fails_while_it_is_converted_is_still_the_old_one() {
    let image = old_disk().finish();
    let disk = start_with(&image);
    for writes in [0, 1, 5, 12] {
        disk.restore_storage(&image);
        reset_ram_state();
        disk.set_crash_after(writes);
        assert!(boot_recovery_sequence().is_err(), "{writes}");
        disk.clear_crash();
        assert!(save_changes().is_err(), "nothing is written on a disk that could not be read");
        simulate_reboot();
        check_all("after a failure");
    }
    disk.restore_storage(&image);
    reset_ram_state();
    disk.inject_failure(64, 1, FailMode::FailRead);
    assert!(boot_recovery_sequence().is_err());
    disk.clear_failures();
    assert!(disk.snapshot_storage() == image);
    simulate_reboot();
    check_all("after a read that failed");
    teardown();
}

/// The first systems had one copy of the list, and no checksum. It could be large enough to cover the place of the second one.
#[test]
fn a_disk_of_the_first_systems_is_converted_too() {
    let old = old_disk();
    let mut image = old.image.clone();
    let list = old.list(1, 0);
    image[64 * BS..][..list.len()].copy_from_slice(&list);
    let disk = start_with(&image);
    boot_recovery_sequence().unwrap();
    check_all("first system");
    assert_store_accounting();

    let mut small = Old::new(700);
    small.next = 330;
    let names: Vec<String> = (0..4200).map(|i| format!("f{i}")).collect();
    let entries: Vec<_> = names.iter().map(|name| (&name[..], blob(name), FILE)).collect();
    small.folder("/", &entries);
    names.iter().for_each(|name| small.put(blob(name), &[]));
    let mut image = small.image.clone();
    let list = small.list(1, 0);
    assert!(list.len() > 64 * BS);
    image[64 * BS..][..list.len()].copy_from_slice(&list);
    drop(disk);
    let _disk = start_with(&image);
    boot_recovery_sequence().unwrap();
    assert_eq!(names.iter().filter(|name| read(name) == Some(vec![])).count(), 4200);
    assert_store_accounting();
    teardown();
}

/// What was damaged stays so: a file is good, or it cannot be read.
#[test]
fn a_damaged_file_of_an_old_disk_does_not_become_a_good_one() {
    let old = old_disk();
    for path in ["/a", "/large", "/d/b"] {
        let mut image = old.finish();
        let entry = old.entries.iter().find(|entry| entry.blob == blob(path)).unwrap();
        image[entry.start as usize * BS + entry.size as usize - 1] ^= 0x20;
        let _disk = start_with(&image);
        boot_recovery_sequence().unwrap();
        assert!(blob_load::content(&blob(path)).is_err(), "{path}");
        let others = ["/a", "/large", "/d/b", "/d/sub/whole"].into_iter().filter(|other| *other != path);
        others.for_each(|other| assert!(read(other).is_some(), "{other}"));
        assert_store_accounting();
        teardown();
    }
}

/// Without the list of the rights, nobody reads more than before.
#[test]
fn a_damaged_list_of_rights_of_an_old_disk_opens_nothing() {
    use attributes::{READ, WRITE};
    let old = old_disk();
    let list = old.entries.last().unwrap();
    for at in [0, 7, 8, 8 + 33, 8 + 68 + 32, 8 + 68 + 36, list.size as usize - 1] {
        let mut image = old.finish();
        image[list.start as usize * BS + at] ^= 0x3F;
        let _disk = start_with(&image);
        boot_recovery_sequence().unwrap();
        for (path, owner) in [("/a", 1000), ("/large", 1001)] {
            let rights = attributes::get(&blob(path)).unwrap();
            for stranger in (900..1100).filter(|uid| *uid != rights.uid) {
                assert!(!rights.permits(stranger, 50, READ) && !rights.permits(stranger, 50, WRITE), "{at} {path}");
            }
            assert!(rights.uid == owner || rights.mode & 0o077 == 0, "{at} {path}");
        }
        assert_eq!(read("/d/second"), Some(bytes(1, 5000)));
        teardown();
    }
}

#[test]
fn one_good_copy_of_an_old_list_is_enough_and_without_any_nothing_is_written() {
    let old = old_disk();
    let mut image = old.finish();
    // The newest copy is the second one, and the first one is damaged.
    let list = old.list(2, 9);
    image[192 * BS..][..list.len()].copy_from_slice(&list);
    image[64 * BS + 300] ^= 1;
    let disk = start_with(&image);
    boot_recovery_sequence().unwrap();
    check_all("second copy");
    // Its version is wrong by one bit: the checksum says that it is ours.
    image[64 * BS..][..list.len()].copy_from_slice(&list);
    image[64 * BS + 4] ^= 8;
    disk.restore_storage(&image);
    simulate_reboot();
    check_all("version");
    for damage in [&|image: &mut Vec<u8>| [64, 192].iter().for_each(|list| image[list * BS + 300] ^= 1) as (), &(|image: &mut Vec<u8>| {
        // Another system, with a list that is good for it.
        for list in [64, 192] {
            image[list * BS + 4] = 7;
            image[list * BS + 200] ^= 1;
        }
    }) as &dyn Fn(&mut Vec<u8>)] {
        let mut image = image.clone();
        damage(&mut image);
        disk.restore_storage(&image);
        reset_ram_state();
        assert!(boot_recovery_sequence().is_err());
        assert!(save_changes().is_err());
        assert!(disk.snapshot_storage() == image);
    }
    teardown();
}

/// Contents where this system keeps something for itself: they move.
#[test]
fn contents_in_the_places_of_this_system_are_moved() {
    let mut old = Old::new(1000);
    let places = [("/tail", 996, 2 * BS + 5), ("/marks", 127, 3 * BS), ("/start", 8, 16 * BS), ("/list", 193, 9 * BS)];
    let names: Vec<_> = places.iter().map(|(path, ..)| (&path[1..], blob(path), FILE)).collect();
    old.next = 400;
    old.folder("/", &names);
    // Small list: it stays inside its first block, and the others are given away by a system that had none of them.
    places.iter().enumerate().for_each(|(i, &(path, start, size))| old.put_at(blob(path), &bytes(i as u8 + 1, size), start));
    let image = old.finish();
    let disk = start_with(&image);
    disk.clear_ordered_log();
    boot_recovery_sequence().unwrap();
    let ops = disk.take_ordered_log();
    assert!(ops.len() > 15);
    let check = |when: &str| {
        for (i, (path, _, size)) in places.iter().enumerate() {
            assert!(read(path) == Some(bytes(i as u8 + 1, *size)), "{when}: {path}");
        }
        assert_store_accounting();
    };
    check("converted");
    let mut now = image;
    for op in &ops {
        if let OrderedOp::Write(lba, data) = op {
            now[*lba as usize * BS..][..BS].copy_from_slice(data);
            disk.restore_storage(&now);
            simulate_reboot();
            check("after a cut");
        }
    }
    teardown();
}

/// A list full of lies: contents over each other, past the end, without an end.
#[test]
fn an_old_list_that_lies_is_refused_and_nothing_is_written() {
    let good = old_disk();
    let edits: [&dyn Fn(&mut Entry); 5] = [
        &|entry| entry.start = good.entries[0].start,
        &|entry| entry.start = 4095,
        &|entry| entry.start = u64::MAX - 1,
        &|entry| entry.size = u64::MAX,
        &|entry| entry.size = 1 << 40,
    ];
    for (i, edit) in edits.iter().enumerate() {
        let mut old = Old { image: good.image.clone(), entries: good.entries.clone(), next: good.next };
        edit(old.entries.iter_mut().find(|entry| entry.blob == blob("/a")).unwrap());
        let image = old.finish();
        let disk = start_with(&image);
        let result = boot_recovery_sequence();
        assert!(result.is_err() && result != Err(ExofsError::NoMemory), "{i}: {result:?}");
        assert!(disk.snapshot_storage() == image, "{i}");
        teardown();
    }
}
