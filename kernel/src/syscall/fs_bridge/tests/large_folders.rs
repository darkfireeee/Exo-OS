//! Folders with many names, that change while somebody lists them.

use alloc::collections::BTreeMap;
use alloc::vec::Vec;

use crate::fs::exofs::syscall::object_fd::open_flags;

use super::super::{FsBridgeError, LinuxStat, fs_close, fs_getdents64, fs_mkdir, fs_open, fs_rename, fs_rmdir, fs_stat, fs_unlink};
use super::support::{init_bridge, parse_dirent_names};

const PID: u32 = 71;

fn touch(path: &[u8]) {
    let fd = fs_open(path, open_flags::O_CREAT | open_flags::O_RDWR, 0o600, PID).unwrap();
    fs_close(fd as u32, PID).unwrap();
}

/// The next names, `None` at the end.
fn next_names(fd: u32, room: usize) -> Option<Vec<Vec<u8>>> {
    let mut out = alloc::vec![0u8; room];
    let size = fs_getdents64(fd, out.as_mut_ptr() as u64, room, PID).unwrap() as usize;
    (size != 0).then(|| parse_dirent_names(&out[..size]))
}

fn open_folder(path: &[u8]) -> u32 {
    fs_open(path, open_flags::O_RDONLY, 0, PID).unwrap() as u32
}

fn all_names(path: &[u8]) -> Vec<Vec<u8>> {
    let fd = open_folder(path);
    let mut names: Vec<_> = core::iter::from_fn(|| next_names(fd, 1000)).flatten().collect();
    fs_close(fd, PID).unwrap();
    names.sort();
    names
}

/// What `rm -r` does: a few names, then they go, then the next ones.
#[test]
fn removing_while_listing_forgets_nobody() {
    init_bridge();
    fs_mkdir(b"/d", 0o755, PID).unwrap();
    for i in 0..400 {
        touch(alloc::format!("/d/file{i}").as_bytes());
    }
    let fd = open_folder(b"/d");
    let mut removed = 0;
    while let Some(names) = next_names(fd, 1000) {
        for name in names {
            fs_unlink(&[b"/d/", &name[..]].concat(), PID).unwrap();
            removed += 1;
        }
    }
    fs_close(fd, PID).unwrap();
    assert_eq!(removed, 400);
    assert_eq!(fs_rmdir(b"/d", PID), Ok(0));
}

/// Whoever is there from the beginning to the end is told once, whatever happens to the others.
#[test]
fn a_listing_tells_everybody_once() {
    init_bridge();
    fs_mkdir(b"/d", 0o755, PID).unwrap();
    for i in 0..300 {
        touch(alloc::format!("/d/stays{i}").as_bytes());
        touch(alloc::format!("/d/goes{i}").as_bytes());
    }
    let fd = open_folder(b"/d");
    let mut seen = BTreeMap::new();
    let mut turn = 0;
    while let Some(names) = next_names(fd, 700) {
        for name in names {
            *seen.entry(name).or_insert(0) += 1;
        }
        for i in turn * 10..(turn * 10 + 10).min(300) {
            fs_unlink(alloc::format!("/d/goes{i}").as_bytes(), PID).unwrap();
            touch(alloc::format!("/d/comes{i}").as_bytes());
        }
        turn += 1;
    }
    fs_close(fd, PID).unwrap();
    assert!(seen.values().all(|&times| times == 1));
    let stayed = (0..300).filter(|i| seen.contains_key(alloc::format!("stays{i}").as_bytes())).count();
    assert_eq!(stayed, 300);
}

/// Thousands of changes, and a list kept beside: what is found by name and what is listed are always the same.
#[test]
fn names_are_found_after_thousands_of_changes() {
    init_bridge();
    fs_mkdir(b"/d", 0o755, PID).unwrap();
    let mut there: BTreeMap<Vec<u8>, u64> = BTreeMap::new();
    let mut random = 0x9E37_79B9_7F4A_7C15u64;
    let mut next = |below: u64| {
        random ^= random << 13;
        random ^= random >> 7;
        random ^= random << 17;
        random % below
    };
    let number = |name: &[u8]| {
        let mut stat = LinuxStat::default();
        fs_stat(&[b"/d/", name].concat(), &mut stat as *mut _ as u64, PID).map(|_| stat.st_ino)
    };
    // Names of all lengths: what a name leaves is not the size of the next one.
    let name_of = |i: u64| alloc::format!("{i}{}", "x".repeat((i * 7 % 200) as usize)).into_bytes();
    for step in 0..6000 {
        let name = name_of(next(700));
        let path = [b"/d/", &name[..]].concat();
        match next(5) {
            0..=2 => {
                touch(&path);
                let now = number(&name).unwrap();
                assert_eq!(*there.entry(name).or_insert(now), now);
            }
            3 => assert_eq!(fs_unlink(&path, PID).is_ok(), there.remove(&name).is_some()),
            _ => {
                let new = name_of(next(700));
                let moved = fs_rename(&path, &[b"/d/", &new[..]].concat(), PID);
                assert_eq!(moved.is_ok(), there.contains_key(&name));
                if let Some(old) = there.remove(&name) {
                    there.insert(new, old);
                }
            }
        }
        if step % 500 == 499 {
            assert_eq!(all_names(b"/d"), there.keys().cloned().collect::<Vec<_>>());
            for i in 0..700 {
                let name = name_of(i);
                assert_eq!(number(&name).ok(), there.get(&name).copied());
            }
        }
    }
    assert_eq!(fs_rmdir(b"/d", PID), Err(FsBridgeError::NotEmpty));
    there.keys().for_each(|name| assert!(fs_unlink(&[b"/d/", &name[..]].concat(), PID).is_ok()));
    assert_eq!(fs_rmdir(b"/d", PID), Ok(0));
}
