//! Names: moved, replaced, made by the native calls.

use alloc::collections::BTreeSet;
use alloc::format;
use alloc::string::ToString;
use alloc::vec::Vec;

use super::super::test_catalog_v2_crash::{simulate_reboot, teardown};
use crate::fs::exofs::syscall::object_fd::open_flags;
use crate::syscall::fs_bridge::path_ops::resolution::path_entry;
use crate::syscall::fs_bridge::{fs_link, fs_open, fs_symlink};
use super::support::{
    BS, PID, blob_of, blob_of_fd, bytes, commit, mapped_blobs, mkdir, names, read, rename, start,
    write_file,
};

// ─────────────────────────────────────────────────────────────────────────────
// FS-01, FS-12: names
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn recreating_a_renamed_file_keeps_both() {
    start();
    mkdir("/d");
    write_file("/d/a", &bytes(1, 3000));
    commit();
    rename("/d/a", "/d/b");
    write_file("/d/a", &bytes(2, 5000));
    assert_eq!(read("/d/b"), Some(bytes(1, 3000)));
    assert_eq!(read("/d/a"), Some(bytes(2, 5000)));
    commit();
    simulate_reboot();
    assert_eq!(read("/d/b"), Some(bytes(1, 3000)));
    assert_eq!(read("/d/a"), Some(bytes(2, 5000)));
    teardown();
}

#[test]
fn directory_or_link_on_the_old_name_keeps_the_renamed_file() {
    start();
    write_file("/a", &bytes(1, 100));
    write_file("/c", &bytes(3, 100));
    commit();
    rename("/a", "/b");
    mkdir("/a");
    write_file("/a/inside", &bytes(2, 100));
    rename("/c", "/e");
    fs_symlink(b"/b", b"/c", PID).expect("symlink");
    for _ in 0..2 {
        assert_eq!(read("/b"), Some(bytes(1, 100)));
        assert_eq!(read("/e"), Some(bytes(3, 100)));
        assert_eq!(names("/a"), BTreeSet::from(["inside".to_string()]));
        assert_eq!(read("/c"), Some(b"/b".to_vec()));
        commit();
        simulate_reboot();
    }
    teardown();
}

#[test]
fn a_new_name_is_never_given_a_blob_still_on_disk() {
    // After a reboot nothing is cached: only the disk knows the blob is in use.
    start();
    write_file("/a", &bytes(1, 100));
    commit();
    rename("/a", "/b");
    commit();
    simulate_reboot();
    write_file("/a", &bytes(2, 100));
    commit();
    simulate_reboot();
    assert_eq!(read("/b"), Some(bytes(1, 100)));
    assert_eq!(read("/a"), Some(bytes(2, 100)));
    teardown();
}

#[test]
fn renaming_a_directory_keeps_its_content() {
    start();
    mkdir("/x");
    mkdir("/x/sub");
    write_file("/x/f", &bytes(1, 100));
    write_file("/x/sub/g", &bytes(2, 200));
    commit();
    rename("/x", "/y");
    for _ in 0..2 {
        assert_eq!(names("/"), BTreeSet::from(["y".to_string()]));
        assert_eq!(names("/y"), BTreeSet::from(["f".to_string(), "sub".to_string()]));
        assert_eq!(read("/y/f"), Some(bytes(1, 100)));
        assert_eq!(read("/y/sub/g"), Some(bytes(2, 200)));
        commit();
        simulate_reboot();
    }
    // The old name is free again, and unrelated to the renamed directory.
    mkdir("/x");
    write_file("/x/h", &bytes(3, 10));
    write_file("/y/n", &bytes(4, 10));
    commit();
    simulate_reboot();
    assert_eq!(names("/x"), BTreeSet::from(["h".to_string()]));
    assert_eq!(names("/y"), BTreeSet::from(["f".to_string(), "n".to_string(), "sub".to_string()]));
    teardown();
}

#[test]
fn a_moved_directory_reports_its_new_path() {
    start();
    mkdir("/x");
    mkdir("/x/sub");
    mkdir("/z");
    let fd = fs_open(b"/x/sub", open_flags::O_RDONLY, 0, PID).expect("open dir") as i32;
    rename("/x", "/z/y");
    // `openat` relative to a directory opened before the move still finds its files.
    write_file("/z/y/sub/f", &bytes(1, 10));
    let f = crate::syscall::fs_bridge::fs_openat(fd, b"f", open_flags::O_RDONLY, 0, PID);
    assert!(f.is_ok(), "openat after a move: {f:?}");
    teardown();
}

#[test]
fn programs_are_found_like_any_other_file() {
    use crate::fs::elf_loader_impl::cache::resolve_program;
    let resolve_blob_id = |path: &[u8]| resolve_program(path).map(|(_, blob)| blob);
    start();
    mkdir("/bin");
    write_file("/bin/a", &bytes(1, 100));
    fs_symlink(b"/bin/a", b"/bin/l", PID).expect("symlink");
    commit();
    let a = blob_of("/bin/a");
    assert_eq!(resolve_blob_id(b"/bin/a").ok(), Some(a));
    assert_eq!(resolve_blob_id(b"/bin/l").ok(), Some(a), "through a symlink");
    rename("/bin/a", "/bin/b");
    assert_eq!(resolve_blob_id(b"/bin/b").ok(), Some(a), "after a rename");
    assert!(resolve_blob_id(b"/bin/a").is_err(), "the old name is gone");
    write_file("/bin/a", &bytes(2, 100));
    assert_eq!(resolve_blob_id(b"/bin/a").ok(), Some(blob_of("/bin/a")), "the new program");
    teardown();
}

#[test]
fn renaming_onto_another_name_of_the_same_file_changes_nothing() {
    start();
    write_file("/a", &bytes(1, 100));
    fs_link(b"/a", b"/l", PID).expect("link");
    rename("/a", "/l");
    // POSIX: both names stay.
    assert_eq!(names("/"), BTreeSet::from(["a".to_string(), "l".to_string()]));
    commit();
    simulate_reboot();
    assert_eq!(read("/a"), Some(bytes(1, 100)));
    assert_eq!(read("/l"), Some(bytes(1, 100)));
    teardown();
}

#[test]
fn a_native_create_keeps_the_content_of_an_existing_file() {
    use super::super::support::{close_fd, create_path, open_path_atomic};
    start();
    write_file("/a", &bytes(1, 5000));
    commit();
    simulate_reboot();
    close_fd(open_path_atomic("/a", open_flags::O_RDWR | open_flags::O_CREAT));
    assert_eq!(read("/a"), Some(bytes(1, 5000)));
    commit();
    simulate_reboot();
    close_fd(create_path("/a"));
    assert_eq!(read("/a"), Some(bytes(1, 5000)));
    commit();
    simulate_reboot();
    assert_eq!(read("/a"), Some(bytes(1, 5000)));
    teardown();
}

#[test]
fn a_native_open_keeps_the_directory_list() {
    // The native calls register the opened file in its directory. When the list is not
    // in the cache they must start from the one on disk, not from an empty one.
    use super::super::support::{close_fd, open_path};
    start();
    mkdir("/d");
    for i in 0..5u8 {
        write_file(&format!("/d/f{i}"), &bytes(i, 10));
    }
    commit();
    simulate_reboot();
    close_fd(open_path("/d/f3", open_flags::O_RDONLY));
    let listed = names("/d");
    for i in 0..5u8 {
        assert!(listed.contains(&format!("f{i}")), "f{i} lost: {listed:?}");
        assert_eq!(read(&format!("/d/f{i}")), Some(bytes(i, 10)));
    }
    teardown();
}

#[test]
fn a_file_created_by_a_native_call_is_an_ordinary_file() {
    use super::super::support::{close_fd, create_path, open_path, write_at};
    start();
    mkdir("/d");
    for path in ["/d/n", "/r"] {
        let fd = create_path(path);
        write_at(fd, b"native", 0);
        close_fd(fd);
        let (blob, kind) = path_entry(path.as_bytes()).expect("it has a name");
        assert_eq!(kind, crate::syscall::fs_bridge::PATH_INDEX_KIND_FILE);
        assert_eq!(read(path), Some(b"native".to_vec()));
        let fd = open_path(path, open_flags::O_RDWR);
        assert_eq!(blob_of_fd(fd), blob);
        close_fd(fd);
    }
    // Same through `open` with O_CREAT, and without any write.
    close_fd(open_path("/d/o", open_flags::O_RDWR | open_flags::O_CREAT));
    write_file("/d/n", b"posix");
    commit();
    simulate_reboot();
    assert_eq!(names("/d"), BTreeSet::from(["n".to_string(), "o".to_string()]));
    assert_eq!(read("/d/n"), Some(b"posix".to_vec()));
    assert_eq!(read("/d/o"), Some(Vec::new()));
    assert_eq!(read("/r"), Some(b"native".to_vec()));
    teardown();
}

#[test]
fn native_calls_follow_renamed_files_and_directories() {
    use super::super::support::{close_fd, create_path, open_path, try_open_path, write_at};
    start();
    mkdir("/d");
    write_file("/d/a", &bytes(1, 100));
    rename("/d/a", "/d/b");
    rename("/d", "/e");
    let fd = open_path("/e/b", open_flags::O_RDWR);
    assert_eq!(blob_of_fd(fd), blob_of("/e/b"));
    close_fd(fd);
    // The old names lead nowhere, and trying them creates nothing.
    assert!(try_open_path("/e/a", open_flags::O_RDWR) < 0);
    assert!(try_open_path("/d/b", open_flags::O_RDWR) < 0);
    assert_eq!(names("/e"), BTreeSet::from(["b".to_string()]));
    // A new file under the old name is another file.
    let fd = create_path("/e/a");
    write_at(fd, b"new", 0);
    close_fd(fd);
    assert_eq!(read("/e/b"), Some(bytes(1, 100)));
    assert_eq!(read("/e/a"), Some(b"new".to_vec()));
    teardown();
}

#[test]
fn a_directory_created_by_a_native_call_is_an_ordinary_directory() {
    use super::super::support::{close_fd, open_dir, parse_dirents, readdir_fd};
    start();
    close_fd(open_dir("/n"));
    write_file("/n/f", &bytes(1, 10));
    mkdir("/n/sub");
    let fd = open_dir("/n");
    let mut listed = parse_dirents(&readdir_fd(fd, 4096));
    close_fd(fd);
    listed.sort();
    const DT_DIR: u8 = 4;
    const DT_REG: u8 = 8;
    assert_eq!(listed, [("f".to_string(), DT_REG), ("sub".to_string(), DT_DIR)]);
    commit();
    simulate_reboot();
    assert_eq!(names("/n"), BTreeSet::from(["f".to_string(), "sub".to_string()]));
    teardown();
}

#[test]
fn native_calls_cannot_write_into_a_directory() {
    use super::super::support::{close_fd, open_dir, try_open_path, try_write_at};
    start();
    mkdir("/d");
    write_file("/d/a", &bytes(1, 10));
    let truncate = open_flags::O_RDWR | open_flags::O_TRUNC;
    for flags in [open_flags::O_RDWR, truncate, truncate | open_flags::O_CREAT] {
        assert!(try_open_path("/d", flags) < 0);
    }
    let fd = open_dir("/d");
    assert!(try_write_at(fd, b"garbage", 0) < 0);
    close_fd(fd);
    assert_eq!(read("/d/a"), Some(bytes(1, 10)));
    teardown();
}

#[test]
fn a_native_delete_removes_the_name_too() {
    use super::super::support::delete_path;
    start();
    mkdir("/d");
    write_file("/d/a", &bytes(1, 5 * BS));
    write_file("/d/keep", &bytes(2, 10));
    fs_link(b"/d/a", b"/d/link", PID).expect("link");
    commit();
    assert_eq!(delete_path("/d/a"), 0);
    assert!(delete_path("/d/a") < 0, "already removed");
    assert!(delete_path("/d") < 0, "not empty");
    assert_eq!(names("/d"), BTreeSet::from(["keep".to_string(), "link".to_string()]));
    commit();
    simulate_reboot();
    assert_eq!(read("/d/link"), Some(bytes(1, 5 * BS)), "the other name still leads to it");
    assert_eq!(delete_path("/d/link"), 0);
    let blobs = mapped_blobs();
    commit();
    assert!(mapped_blobs() < blobs + 2, "its blocks are given back");
    teardown();
}
