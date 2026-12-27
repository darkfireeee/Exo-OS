//! Several programs at once on the same files.

use alloc::collections::BTreeSet;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;

use super::super::test_catalog_v2_crash::{simulate_reboot, teardown};
use crate::fs::exofs::cache::blob_cache::BLOB_CACHE;
use crate::fs::exofs::syscall::object_store;
use crate::syscall::fs_bridge::path_ops::resolution::path_entry;
use crate::syscall::fs_bridge::{
    fs_close, fs_ftruncate, fs_mkdir, fs_read, fs_unlink, FsBridgeError,
};
use super::support::{
    BS, PID, blob_content, blob_of, bytes, check_blocks_after_boot, commit, forget_saved_content,
    mkdir, names, open_rw, read, rename, start, together, write_fd, write_file,
};

#[test]
fn writing_to_an_open_file_that_left_the_cache_keeps_the_rest() {
    start();
    let old = bytes(3, 3 * BS + 100);
    write_file("/log", &old);
    commit();
    let fd = open_rw("/log");
    forget_saved_content();
    write_fd(fd, b"hello");
    let mut expected = old.clone();
    expected[..5].copy_from_slice(b"hello");
    assert_eq!(read("/log").map(|d| d.len()), Some(old.len()));
    assert_eq!(read("/log"), Some(expected.clone()));
    commit();
    forget_saved_content();
    // Same for a file that is made longer, then shorter.
    fs_ftruncate(fd, (4 * BS) as u64, PID).expect("grow");
    expected.resize(4 * BS, 0);
    assert_eq!(read("/log"), Some(expected.clone()));
    commit();
    forget_saved_content();
    fs_ftruncate(fd, 50, PID).expect("shrink");
    fs_close(fd, PID).expect("close");
    commit();
    simulate_reboot();
    assert_eq!(read("/log"), Some(expected[..50].to_vec()));
    teardown();
}

#[test]
fn reading_an_open_file_that_left_the_cache_works() {
    start();
    let data = bytes(5, 2 * BS);
    write_file("/a", &data);
    commit();
    let fd = open_rw("/a");
    forget_saved_content();
    let mut out = vec![0u8; 2 * BS];
    let n = fs_read(fd, out.as_mut_ptr() as u64, out.len(), PID).expect("read");
    assert_eq!(n as usize, out.len());
    assert_eq!(out, data);
    fs_close(fd, PID).expect("close");
    teardown();
}

// ─────────────────────────────────────────────────────────────────────────────
// FS-19: two programs at the same time
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn a_file_written_while_another_program_loads_it_keeps_the_write() {
    let dev = start();
    let old = bytes(3, 2 * BS);
    write_file("/shared", &old);
    commit();
    let blob = blob_of("/shared");
    let fd = open_rw("/shared");
    forget_saved_content();
    path_entry(b"/shared").expect("the directory is loaded, not the file");
    // The first program is reading the file from the disk when the second one writes.
    dev.after_next_read(move |_| write_fd(fd, b"second"));
    let reader = open_rw("/shared");
    let mut expected = old;
    expected[..6].copy_from_slice(b"second");
    assert_eq!(blob_content(&blob), Some(expected.clone()));
    fs_close(reader, PID).expect("close");
    fs_close(fd, PID).expect("close");
    commit();
    simulate_reboot();
    assert_eq!(read("/shared"), Some(expected));
    teardown();
}

#[test]
fn a_file_changed_and_saved_while_another_program_loads_it_keeps_the_change() {
    let dev = start();
    write_file("/shared", &bytes(3, 2 * BS));
    commit();
    let blob = blob_of("/shared");
    forget_saved_content();
    path_entry(b"/shared").expect("the directory is loaded, not the file");
    // While the first program reads, the second one replaces the content, which is saved
    // and leaves the cache: what the first one has read is then out of date.
    dev.after_next_read(|_| {
        write_file("/shared", &bytes(4, 100));
        commit();
        forget_saved_content();
    });
    fs_close(open_rw("/shared"), PID).expect("close");
    assert_eq!(BLOB_CACHE.get(&blob).map(|d| d.to_vec()), Some(bytes(4, 100)));
    teardown();
}

#[test]
fn a_file_saved_elsewhere_while_it_is_read_is_never_mixed() {
    let dev = start();
    write_file("/a", &bytes(3, 3 * BS));
    commit();
    let blob = blob_of("/a");
    dev.after_next_read(|_| {
        // The file moves, and its former blocks are given to another one.
        write_file("/a", &bytes(4, 3 * BS));
        commit();
        commit();
        for i in 0..12u8 {
            write_file(&format!("/x{i}"), &bytes(0x50 + i, 3 * BS));
        }
        commit();
    });
    let data = object_store::load_blob_data_if_available(&blob).expect("disk read");
    assert_eq!(data, Some(bytes(4, 3 * BS)));
    teardown();
}

#[test]
fn a_name_added_while_another_program_loads_the_directory_is_kept() {
    let dev = start();
    mkdir("/d");
    write_file("/d/old", &bytes(1, 10));
    commit();
    forget_saved_content();
    path_entry(b"/d").expect("the root is loaded, not the directory");
    dev.after_next_read(|_| write_file("/d/new", &bytes(2, 10)));
    assert_eq!(read("/d/old"), Some(bytes(1, 10)));
    assert_eq!(names("/d"), BTreeSet::from(["old".to_string(), "new".to_string()]));
    commit();
    simulate_reboot();
    assert_eq!(read("/d/new"), Some(bytes(2, 10)));
    teardown();
}

#[test]
fn programs_working_in_the_same_directory_lose_nothing() {
    start();
    mkdir("/d");
    mkdir("/e");
    commit();
    // Each program creates, moves, and removes its own files in shared directories.
    together(4, |n| {
        for i in 0..30u32 {
            write_file(&format!("/d/{n}-{i}"), &bytes(i as u8, 20 + i as usize));
            match i % 3 {
                0 => rename(&format!("/d/{n}-{i}"), &format!("/e/{n}-{i}")),
                1 => {
                    fs_unlink(format!("/d/{n}-{i}").as_bytes(), PID).expect("unlink");
                }
                _ => {}
            }
        }
    });
    let expected = |rest: u32| -> BTreeSet<String> {
        (0..4).flat_map(|n| (0..30u32).filter(move |i| i % 3 == rest).map(move |i| format!("{n}-{i}"))).collect()
    };
    assert_eq!(names("/d"), expected(2));
    assert_eq!(names("/e"), expected(0));
    commit();
    simulate_reboot();
    assert_eq!(names("/d"), expected(2));
    assert_eq!(names("/e"), expected(0));
    for (dir, rest) in [("/d", 2), ("/e", 0)] {
        for name in expected(rest) {
            let i: usize = name.split_once('-').expect("name").1.parse().expect("number");
            assert_eq!(read(&format!("{dir}/{name}")), Some(bytes(i as u8, 20 + i)));
        }
    }
    check_blocks_after_boot();
    teardown();
}

#[test]
fn programs_creating_the_same_directory_lose_nothing() {
    start();
    together(4, |n| {
        for i in 0..20 {
            match fs_mkdir(format!("/d{i}").as_bytes(), 0o755, PID) {
                Ok(_) | Err(FsBridgeError::Exists) => {}
                Err(e) => panic!("mkdir: {e:?}"),
            }
            write_file(&format!("/d{i}/{n}"), &bytes(n as u8, 30));
        }
    });
    commit();
    simulate_reboot();
    for i in 0..20 {
        assert_eq!(names(&format!("/d{i}")).len(), 4, "/d{i}");
        for n in 0..4u8 {
            assert_eq!(read(&format!("/d{i}/{n}")), Some(bytes(n, 30)));
        }
    }
    teardown();
}

#[test]
fn programs_writing_parts_of_the_same_file_lose_nothing() {
    start();
    write_file("/base", &bytes(9, 8 * BS));
    commit();
    // Each program owns two blocks of the file and rewrites them in small pieces.
    together(4, |n| {
        let fd = open_rw("/base");
        for round in 0..40u8 {
            for piece in 0..4usize {
                let at = n as usize * 2 * BS + piece * BS / 2;
                let data = vec![round ^ n as u8 ^ 0x40; BS / 2];
                crate::syscall::fs_bridge::fs_pwrite64(fd, data.as_ptr() as u64, data.len(), at as u64, PID)
                    .expect("pwrite");
            }
        }
        fs_close(fd, PID).expect("close");
    });
    let expected: Vec<u8> = (0..4u8).flat_map(|n| vec![39 ^ n ^ 0x40; 2 * BS]).collect();
    assert_eq!(read("/base"), Some(expected.clone()));
    commit();
    simulate_reboot();
    assert_eq!(read("/base"), Some(expected));
    teardown();
}
