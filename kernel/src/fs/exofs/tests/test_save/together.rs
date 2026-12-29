//! Several processors in the files at the same time: `syscall/together/names.rs`.

use alloc::format;
use alloc::vec;

use super::super::crash::{simulate_reboot, teardown};
use super::super::support::FailMode;
use super::support::{BLOCKS_16_MIB, PID, blob_of, bytes, commit, mkdir, read, start, write_file};
use crate::arch::x86_64::smp::kernel_lock::as_one_that_shares;
use crate::fs::exofs::cache::blob_cache::BLOB_CACHE;
use crate::fs::exofs::syscall::blob_names;
use crate::fs::exofs::syscall::object_fd::{OBJECT_TABLE, open_flags};
use crate::syscall::fs_bridge::rights::put_in_quarantine;
use crate::syscall::fs_bridge::{
    FsBridgeError, LinuxStat, fs_access, fs_close, fs_open, fs_pread64, fs_stat, fs_unlink,
};

fn size(path: &str) -> Result<i64, FsBridgeError> {
    let mut stat = LinuxStat::default();
    fs_stat(path.as_bytes(), (&raw mut stat) as u64, PID).map(|_| stat.st_size)
}

fn open(path: &str, flags: u32) -> Result<i64, FsBridgeError> {
    fs_open(path.as_bytes(), flags, 0o644, PID)
}

fn close(fd: i64) {
    fs_close(fd as u32, PID).expect("close");
}

/// Reading the disk takes long, and the driver has one request at a time.
#[test]
fn one_that_shares_leaves_what_is_on_the_disk_to_one_that_is_alone() {
    let dev = start();
    mkdir("/d");
    write_file("/d/f", &bytes(3, 9000));
    commit();
    simulate_reboot();
    // The disk would answer an error to whoever reads it.
    let without_disk = |work: &dyn Fn()| {
        dev.inject_failure(0, BLOCKS_16_MIB as u64, FailMode::FailRead);
        as_one_that_shares(work);
        dev.clear_failures();
    };
    let is_open = OBJECT_TABLE.open_count();
    without_disk(&|| {
        assert_eq!(size("/d/f"), Err(FsBridgeError::Alone));
        assert_eq!(open("/d/f", open_flags::O_RDONLY), Err(FsBridgeError::Alone));
        assert_eq!(fs_access(b"/d/f", 4, PID), Err(FsBridgeError::Alone));
        assert_eq!(open("/d", open_flags::O_RDONLY), Err(FsBridgeError::Alone));
    });
    assert_eq!(OBJECT_TABLE.open_count(), is_open);
    // Its folders are there from now on, and not its content.
    assert_eq!(size("/d/f"), Ok(9000));
    without_disk(&|| {
        assert_eq!(size("/d/f"), Ok(9000));
        assert_eq!(open("/d/f", open_flags::O_RDONLY), Err(FsBridgeError::Alone));
    });
    assert_eq!(OBJECT_TABLE.open_count(), is_open);
    close(open("/d/f", open_flags::O_RDONLY).expect("alone"));
    without_disk(&|| {
        for path in ["/d/f", "/d"] {
            close(open(path, open_flags::O_RDONLY).expect("in memory"));
        }
        assert_eq!(fs_access(b"/d/f", 4, PID), Ok(0));
        assert_eq!(size("/"), Ok(BLOB_CACHE.len(&blob_names::ROOT).expect("root") as i64));
        // Answers as good as any other.
        assert_eq!(size("/d/g"), Err(FsBridgeError::NotFound));
        assert_eq!(size("/d/f/g"), Err(FsBridgeError::NotDir));
        assert_eq!(open("/d/g", open_flags::O_RDONLY), Err(FsBridgeError::NotFound));
    });
    assert_eq!(OBJECT_TABLE.open_count(), is_open);
    teardown();
}

/// Whatever changes something waits until nobody else is there, however it is asked.
#[test]
fn one_that_shares_changes_nothing() {
    start();
    write_file("/f", b"before");
    as_one_that_shares(|| {
        for flags in [open_flags::O_WRONLY, open_flags::O_RDWR, open_flags::O_TRUNC, open_flags::O_CREAT] {
            assert_eq!(open("/f", flags), Err(FsBridgeError::Alone), "{flags:o}");
        }
        assert_eq!(open("/new", open_flags::O_CREAT), Err(FsBridgeError::Alone));
        assert_eq!(size("/new"), Err(FsBridgeError::NotFound));
    });
    assert_eq!(read("/f").as_deref(), Some(&b"before"[..]));
    teardown();
}

/// The rights are the same ones: nobody opens a file in quarantine.
#[test]
fn one_that_shares_is_refused_what_it_would_be_refused_alone() {
    start();
    write_file("/f", b"secret");
    put_in_quarantine(blob_of("/f"));
    let (alone, together) = (open("/f", open_flags::O_RDONLY), as_one_that_shares(|| open("/f", open_flags::O_RDONLY)));
    assert_eq!(alone, together);
    assert_eq!(together, Err(FsBridgeError::PermDenied));
    teardown();
}

/// No number is given twice, none is lost, and each one leads to its file.
#[test]
fn four_processors_open_and_close() {
    const TURNS: usize = if cfg!(debug_assertions) { 300 } else { 5_000 };
    start();
    mkdir("/d");
    let contents: alloc::vec::Vec<_> = (0..4).map(|k| bytes(k + 1, 5000 + usize::from(k))).collect();
    for (k, content) in contents.iter().enumerate() {
        write_file(&format!("/d/{k}"), content);
    }
    let is_open = OBJECT_TABLE.open_count();
    let contents = &contents;
    std::thread::scope(|scope| {
        for me in 0..4 {
            scope.spawn(move || {
                as_one_that_shares(|| {
                    let mut part = vec![0u8; 5000];
                    for turn in 0..TURNS {
                        // One file for everybody, and one for each.
                        let which = if turn % 2 == 0 { 0 } else { me };
                        let path = format!("/d/{which}");
                        assert_eq!(size(&path), Ok(contents[which].len() as i64));
                        let fd = open(&path, open_flags::O_RDONLY).expect("open");
                        let folder = open("/d", open_flags::O_RDONLY).expect("folder");
                        assert_eq!(fs_pread64(fd as u32, part.as_mut_ptr() as u64, part.len(), 0, PID), Ok(5000));
                        assert!(part[..] == contents[which][..5000], "the content of another file");
                        close(folder);
                        close(fd);
                    }
                });
            });
        }
    });
    assert_eq!(OBJECT_TABLE.open_count(), is_open);
    for k in 0..4 {
        fs_unlink(format!("/d/{k}").as_bytes(), PID).expect("nobody has it open any more");
    }
    teardown();
}

/// One that has fallen asleep in the middle of a change of names has the lock. The others start again alone, and wait.
#[test]
fn names_that_move_are_seen() {
    assert!(blob_names::are_names_still());
    let names = blob_names::lock_names();
    assert!(!blob_names::are_names_still());
    drop(names);
    assert!(blob_names::are_names_still());
}
