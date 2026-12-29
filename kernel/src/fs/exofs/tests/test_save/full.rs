//! A disk that is full, or in pieces.

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::format;
use alloc::string::ToString;
use alloc::vec;
use alloc::vec::Vec;

use super::super::crash::{assert_store_accounting, simulate_reboot, teardown};
use crate::fs::exofs::cache::blob_cache::BLOB_CACHE;
use crate::fs::exofs::core::{BlobId, ExofsError};
use crate::fs::exofs::syscall::saving::save_changes;
use crate::fs::exofs::store;
use crate::syscall::fs_bridge::{fs_close, fs_fallocate, fs_ftruncate, fs_lseek, fs_pwrite64, fs_sync, fs_truncate, fs_unlink, fs_write, FsBridgeError};
use super::support::{
    BS, PID, blob_of, bytes, commit, fill_disk, free_blocks, mkdir, names, open_rw, read, start,
    try_to_write, write_file, write_unasked,
};

#[test]
fn a_file_too_big_for_the_disk_does_not_stop_the_others() {
    start();
    mkdir("/d");
    write_file("/d/old", &bytes(9, 100));
    commit();
    write_file("/d/old", &bytes(8, 200));
    for i in 0..20u8 {
        write_file(&format!("/d/p{i}"), &bytes(i, 100));
    }
    write_unasked("/d/huge", &bytes(1, 4100 * BS));
    assert_eq!(save_changes().err(), Some(ExofsError::NoSpace));
    assert_store_accounting();
    assert!(BLOB_CACHE.is_dirty(&blob_of("/d/huge")), "still to save if space comes back");
    simulate_reboot();
    for i in 0..20u8 {
        assert_eq!(read(&format!("/d/p{i}")), Some(bytes(i, 100)));
    }
    assert_eq!(read("/d/old"), Some(bytes(8, 200)));
    // The file that did not fit is listed, empty, and can be removed.
    assert_eq!(read("/d/huge"), Some(Vec::new()));
    fs_unlink(b"/d/huge", PID).expect("remove the empty file");
    teardown();
}

/// One byte written far after the end of a file, further than the whole disk: the disk must still be good at the next start.
#[test]
fn a_byte_beyond_the_size_of_the_disk_does_not_spoil_it() {
    start();
    write_file("/good", &bytes(1, 100));
    write_file("/far", b"x");
    commit();
    let blocks = store::mounted().unwrap().expect("a disk").room().total;
    let byte = [7u8];
    let mut refused = 0;
    for at in [blocks * BS as u64 - 1, blocks * BS as u64, blocks * BS as u64 + 5, 1 << 40, 1 << 52, i64::MAX as u64 - 1, i64::MAX as u64] {
        let fd = open_rw("/far");
        refused += u32::from(fs_pwrite64(fd, byte.as_ptr() as u64, 1, at, PID).is_err());
        refused += u32::from(fs_lseek(fd, at as i64, 0, PID).is_err() || fs_write(fd, byte.as_ptr() as u64, 1, PID).is_err());
        refused += u32::from(fs_ftruncate(fd, at + 1, PID).is_err());
        refused += u32::from(fs_fallocate(fd, 0, at, 1, PID).is_err());
        fs_close(fd, PID).expect("close");
        save_changes().expect("save");
        assert_store_accounting();
        simulate_reboot();
        assert_eq!(read("/good"), Some(bytes(1, 100)), "{at:#x}");
        assert!(store::mounted().is_ok(), "{at:#x}");
    }
    assert_eq!(refused, 6 * 4);
    teardown();
}

#[test]
fn an_update_that_does_not_fit_keeps_the_old_version() {
    start();
    write_file("/big", &bytes(1, 2100 * BS));
    commit();
    write_unasked("/big", &bytes(2, 2100 * BS));
    assert_eq!(save_changes().err(), Some(ExofsError::NoSpace));
    assert_eq!(fs_sync(PID), Err(FsBridgeError::NoSpace), "sync must report it");
    assert_store_accounting();
    simulate_reboot();
    assert_eq!(read("/big"), Some(bytes(1, 2100 * BS)));
    teardown();
}

#[test]
fn files_never_take_the_last_blocks() {
    // Saving a list of names needs new blocks too: a disk filled by files must still
    // accept removals, new names, and the record of each save.
    start();
    for d in 0..3 {
        mkdir(&format!("/d{d}"));
    }
    commit();
    let mut size = 1024;
    let mut n = 0;
    while size > 0 {
        write_unasked(&format!("/d0/f{n}"), &bytes(n as u8, size * BS));
        if save_changes().is_err() {
            fs_unlink(format!("/d0/f{n}").as_bytes(), PID).expect("unlink");
            commit();
            size /= 2;
        }
        n += 1;
    }
    let left = free_blocks();
    assert!((8..=40).contains(&left), "{left} blocks left");
    // Three directories change at once, although no file could be added.
    write_file("/d1/empty", &[]);
    mkdir("/d2/sub");
    fs_unlink(b"/d0/f0", PID).expect("unlink");
    commit();
    assert!(free_blocks() >= 1024);
    assert_store_accounting();
    simulate_reboot();
    assert!(!names("/d0").contains("f0"));
    assert_eq!(names("/d1"), BTreeSet::from(["empty".to_string()]));
    assert_eq!(names("/d2"), BTreeSet::from(["sub".to_string()]));
    teardown();
}

#[test]
fn a_file_can_be_rewritten_with_little_space_left() {
    // The reserve must not freeze a small file on a disk that is almost full.
    start();
    write_file("/conf", &bytes(1, 100));
    commit();
    fill_disk(6);
    write_file("/conf", &bytes(2, 100));
    commit();
    simulate_reboot();
    assert_eq!(read("/conf"), Some(bytes(2, 100)));
    write_unasked("/more", &bytes(3, 100));
    assert_eq!(save_changes().err(), Some(ExofsError::NoSpace), "but nothing can be added");
    teardown();
}

/// A program learns that its file does not fit while it writes it, and whatever was accepted is kept.
#[test]
fn a_write_that_the_disk_cannot_take_is_refused_at_once() {
    start();
    mkdir("/d");
    let (mut kept, mut refused) = (BTreeMap::new(), 0);
    for n in 0..400u32 {
        let (path, data) = (format!("/d/f{n}"), bytes(n as u8, (n as usize * 7 % 30 + 1) * BS - 50));
        match try_to_write(&path, &data) {
            Ok(()) => drop(kept.insert(path, data)),
            Err(error) => {
                assert_eq!(error, FsBridgeError::NoSpace);
                refused += 1;
                fs_unlink(path.as_bytes(), PID).expect("unlink");
            }
        }
    }
    assert!(kept.len() > 100 && refused > 20, "{} files, {refused} refused", kept.len());
    assert!(free_blocks() < 64, "{} blocks left", free_blocks());
    commit();
    // Nor a size that no file can have here. What would be added is zeros, that take no room, but not for ever.
    let (path, data) = kept.last_key_value().expect("files");
    assert_eq!(fs_truncate(path.as_bytes(), 5000 * BS as u64, PID), Err(FsBridgeError::NoSpace));
    assert_eq!(read(path).as_ref(), Some(data));
    simulate_reboot();
    for (path, data) in &kept {
        assert!(read(path).as_ref() == Some(data), "{path}");
    }
    assert_eq!(names("/d").len(), kept.len());
    teardown();
}

/// Room is not lost to files that were removed, nor to the ones that are written again and again.
#[test]
fn room_comes_back_without_waiting_for_a_save() {
    start();
    mkdir("/d");
    for turn in 0..12u8 {
        // A large part of the disk each time, and nobody calls `sync`.
        try_to_write("/d/big", &bytes(turn, 1200 * BS)).unwrap_or_else(|error| panic!("turn {turn}: {error:?}"));
        fs_unlink(b"/d/big", PID).expect("unlink");
    }
    for turn in 0..12u8 {
        write_file("/d/same", &bytes(turn, 1200 * BS));
    }
    commit();
    simulate_reboot();
    assert_eq!(read("/d/same"), Some(bytes(11, 1200 * BS)));
    teardown();
}

/// A disk whose free blocks are here and there has room for a large file: its blocks do not have to follow each other.
#[test]
fn a_disk_in_pieces_has_as_much_room_as_another_one() {
    start();
    mkdir("/d");
    let name = |i: usize| format!("/d/f{i}");
    for i in 0..125 {
        write_file(&name(i), &bytes(i as u8, 30 * BS));
    }
    commit();
    (0..125).step_by(2).for_each(|i| drop(fs_unlink(name(i).as_bytes(), PID).expect("unlink")));
    commit();
    let free = crate::syscall::fs_bridge::statfs_snapshot().f_bfree as usize;
    assert!(free > 1850, "{free} blocks left");
    assert_eq!(try_to_write("/d/too-large", &bytes(98, (free + 1) * BS)), Err(FsBridgeError::NoSpace));
    assert_eq!(read("/d/too-large"), Some(vec![]));
    let large = bytes(99, (free - 20) * BS);
    assert_eq!(try_to_write("/d/large", &large), Ok(()));
    commit();
    assert_store_accounting();
    simulate_reboot();
    assert!(read("/d/large") == Some(large));
    (1..125).step_by(2).for_each(|i| assert!(read(&name(i)) == Some(bytes(i as u8, 30 * BS)), "{i}"));
    teardown();
}

/// Files of all sizes come and go on a disk that is nearly full: all that was accepted can be saved, always.
#[test]
fn what_is_accepted_is_saved_on_a_worn_disk() {
    let mut refused = 0;
    for seed in 1..=12u64 {
        start();
        mkdir("/d");
        commit();
        let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15);
        let mut random = |below: u64| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 11) % below
        };
        let mut files = BTreeMap::new();
        for step in 0..260u32 {
            let path = format!("/d/f{}", random(40));
            match random(10) {
                0..=2 if files.remove(&path).is_some() => drop(fs_unlink(path.as_bytes(), PID).expect("unlink")),
                3 => {
                    save_changes().unwrap_or_else(|error| panic!("seed {seed}, step {step}: {error:?}"));
                }
                _ => {
                    let blocks = if random(4) == 0 { random(700) } else { random(90) } as usize;
                    let data = bytes(step as u8, blocks * BS + random(BS as u64) as usize);
                    // A new file: a refused write leaves what was there before.
                    if files.contains_key(&path) {
                        continue;
                    }
                    match try_to_write(&path, &data) {
                        Ok(()) => drop(files.insert(path, data)),
                        Err(error) => {
                            assert_eq!(error, FsBridgeError::NoSpace);
                            refused += 1;
                            fs_unlink(path.as_bytes(), PID).expect("unlink");
                        }
                    }
                }
            }
        }
        save_changes().unwrap_or_else(|error| panic!("seed {seed}, at the end: {error:?}"));
        assert!(files.len() > 10, "seed {seed}: {} files", files.len());
        assert_store_accounting();
        simulate_reboot();
        for (path, data) in &files {
            assert!(read(path).as_ref() == Some(data), "seed {seed}: {path}");
        }
        teardown();
    }
    assert!(refused > 20, "{refused} files refused");
}

/// `df`: what it says is what fits.
#[test]
fn the_room_that_is_told_is_the_room_there_is() {
    start();
    write_file("/a", &bytes(1, 300 * BS));
    let told = |_: ()| crate::syscall::fs_bridge::statfs_snapshot();
    let before = told(());
    assert_eq!(before.f_blocks, 4096);
    commit();
    assert!(told(()).f_bfree.abs_diff(before.f_bfree) <= 8);
    let free = told(()).f_bfree as usize;
    assert_eq!(try_to_write("/too-big", &bytes(2, (free + 1) * BS)), Err(FsBridgeError::NoSpace));
    assert_eq!(try_to_write("/fits", &bytes(3, (free - 8) * BS)), Ok(()));
    commit();
    assert!(told(()).f_bfree <= 8);
    teardown();
}

#[test]
fn a_completely_full_disk_can_be_emptied() {
    start();
    mkdir("/d");
    write_file("/d/a", &bytes(1, 100 * BS));
    write_file("/d/b", &bytes(2, 100 * BS));
    commit();
    // Use every remaining block.
    fill_disk(0);
    assert_eq!(free_blocks(), 0);

    fs_unlink(b"/d/a", PID).expect("unlink on a full disk");
    save_changes().expect("the removed file makes room for the save");
    assert!(free_blocks() >= 90, "space given back: {}", free_blocks());
    assert_store_accounting();
    simulate_reboot();
    assert_eq!(names("/d"), BTreeSet::from(["b".to_string()]));
    assert_eq!(read("/d/b"), Some(bytes(2, 100 * BS)));
    teardown();
}
