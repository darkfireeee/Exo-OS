//! `/.versions`: what a program sees there, and all that it may try.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use super::super::crash::{assert_store_accounting, simulate_reboot, teardown};
use super::support::{blob_of, bytes, commit, disk, mkdir, read, rename, start, write_file, BS, PID};
use crate::fs::exofs::syscall::attributes;
use crate::fs::exofs::syscall::object_fd::open_flags;
use crate::fs::exofs::syscall::points::look_at_the_clock;
use crate::syscall::fs_bridge::path_ops::former::is_former;
use crate::syscall::fs_bridge::path_ops::resolution::list_names;
use crate::syscall::fs_bridge::{
    fs_access, fs_chmod, fs_chown, fs_close, fs_link, fs_mkdir, fs_open, fs_rename, fs_rmdir, fs_symlink, fs_truncate, fs_unlink, FsBridgeError,
};

fn names_in(folder: &str) -> Vec<String> {
    let mut out = Vec::new();
    list_names(&blob_of(folder), 0, |_, name, _, _| {
        out.push(String::from_utf8(name.to_vec()).expect("utf-8"));
        true
    })
    .expect("list");
    out
}

/// Files, then a point, then everything is spoilt or removed.
fn spoilt_since_a_point() -> String {
    start();
    mkdir("/home");
    mkdir("/home/work");
    write_file("/home/a", &bytes(1, 3 * BS));
    write_file("/home/work/large", &bytes(2, 300 * BS));
    write_file("/home/secret", b"for everybody, then");
    fs_symlink(b"work/large", b"/home/link", PID).expect("link");
    commit();
    look_at_the_clock().expect("a point");
    write_file("/home/a", &bytes(9, 2 * BS));
    write_file("/home/work/large", &bytes(8, 290 * BS));
    fs_unlink(b"/home/work/large", PID).expect("unlink");
    fs_rmdir(b"/home/work", PID).expect("rmdir");
    fs_chmod(b"/home/secret", 0o600, PID).expect("chmod");
    commit();
    let points = names_in("/.versions");
    assert_eq!(points.len(), 1);
    format!("/.versions/{}", points[0])
}

#[test]
fn a_point_shows_every_file_as_it_was() {
    let point = spoilt_since_a_point();
    let check = || {
        let at = |path: &str| format!("{point}{path}");
        assert_eq!(read(&at("/home/a")), Some(bytes(1, 3 * BS)));
        assert_eq!(read(&at("/home/work/large")), Some(bytes(2, 300 * BS)));
        assert_eq!(read(&at("/home/none")), None);
        let mut names = names_in(&at("/home"));
        names.sort();
        assert_eq!(names, ["a", "link", "secret", "work"]);
        // And the others are what they are now.
        assert_eq!(read("/home/a"), Some(bytes(9, 2 * BS)));
        assert_eq!(read("/home/work/large"), None);
        // It was open to everybody, and it is not any more.
        let mode = |path: &str| attributes::get(&blob_of(path)).expect("rights").mode & 0o777;
        assert_eq!((mode(&at("/home/a")), mode(&at("/home/secret")), mode("/home/secret")), (0o644, 0o600, 0o600));
        assert_store_accounting();
    };
    check();
    simulate_reboot();
    check();
    // A list of the root does not show it, but whoever asks for it by its name finds it.
    assert!(!names_in("/").contains(&".versions".into()));
    assert_eq!(fs_access(b"/.versions", 4, PID), Ok(0));
    assert_eq!(read("/.versions/1999-01-01_00-00-00/home/a"), None);
    teardown();
}

#[test]
fn nothing_there_can_be_changed() {
    let point = spoilt_since_a_point();
    let at = |path: &str| format!("{point}{path}").into_bytes();
    let (file, folder) = (at("/home/a"), at("/home/work"));
    let refused = Err(FsBridgeError::ReadOnly);
    for flags in [open_flags::O_RDWR, open_flags::O_WRONLY, open_flags::O_RDONLY | open_flags::O_TRUNC, open_flags::O_RDWR | open_flags::O_CREAT] {
        assert!(fs_open(&file, flags, 0o644, PID).is_err(), "{flags:o}");
    }
    assert!(fs_open(&at("/home/new"), open_flags::O_RDWR | open_flags::O_CREAT, 0o644, PID).is_err());
    assert!(fs_truncate(&file, 0, PID).is_err());
    assert!(fs_chmod(&file, 0o777, PID).is_err());
    assert!(fs_chown(&file, 0, 0, PID).is_err());
    assert_eq!(fs_unlink(&file, PID), refused);
    assert_eq!(fs_mkdir(&at("/home/new"), 0o755, PID), refused);
    assert_eq!(fs_rename(&file, b"/home/b", PID), refused);
    assert_eq!(fs_rename(b"/home/a", &at("/home/b"), PID), refused);
    assert_eq!(fs_link(&file, b"/home/b", PID), refused);
    assert_eq!(fs_link(b"/home/a", &at("/home/b"), PID), refused);
    assert_eq!(fs_symlink(b"x", &at("/home/b"), PID), refused);
    assert!(fs_rmdir(&folder, PID).is_err());
    for path in [&b"/.versions"[..], point.as_bytes()] {
        assert!(fs_rmdir(path, PID).is_err());
        assert!(fs_unlink(path, PID).is_err());
        assert!(fs_rename(path, b"/elsewhere", PID).is_err());
        assert!(fs_chmod(path, 0o777, PID).is_err());
    }
    assert!(fs_mkdir(b"/.versions/mine", 0o755, PID).is_err());
    // The root has no name like this one, and never gets it.
    write_file("/other", b"x");
    assert!(fs_rename(b"/other", b"/.versions", PID).is_err());
    assert!(fs_mkdir(b"/.versions", 0o755, PID).is_err());
    // One that is read stays open, and is still what it was after all this.
    let fd = fs_open(&file, open_flags::O_RDONLY, 0, PID).expect("open") as u32;
    commit();
    assert_eq!(read(&format!("{point}/home/a")), Some(bytes(1, 3 * BS)));
    fs_close(fd, PID).expect("close");
    assert!(is_former(&blob_of(&format!("{point}/home/a"))) && !is_former(&blob_of("/home/a")));
    assert_store_accounting();
    simulate_reboot();
    assert_eq!(read(&format!("{point}/home/a")), Some(bytes(1, 3 * BS)));
    assert_eq!(disk().points().len(), 1);
    // What was there comes back by a copy.
    write_file("/home/a", &read(&format!("{point}/home/a")).unwrap());
    rename("/home/a", "/home/back");
    commit();
    assert_eq!(read("/home/back"), Some(bytes(1, 3 * BS)));
    teardown();
}
