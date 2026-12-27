//! Locks go with their holder, and are split and replaced as POSIX says.

use crate::fs::exofs::syscall::object_fd::open_flags;

use super::super::{
    F_RDLCK, F_SETLK, F_UNLCK, F_WRLCK, FsBridgeError, LOCK_EX, LOCK_NB, LOCK_UN, LinuxFlock, close_exec_handles_for_pid,
    fs_close, dup_handle_for_fork, fs_fcntl, fs_flock, fs_open,
};
use super::support::init_bridge;

const A: u32 = 71;
const B: u32 = 72;
const TRY: u32 = LOCK_EX | LOCK_NB;

fn open(path: &[u8], pid: u32) -> u32 {
    fs_open(path, open_flags::O_RDWR | open_flags::O_CREAT, 0o666, pid).unwrap() as u32
}

fn ask(fd: u32, pid: u32, kind: i16, start: i64, length: i64) -> Result<i64, FsBridgeError> {
    let lock = LinuxFlock { l_type: kind, l_whence: 0, l_start: start, l_len: length, l_pid: 0 };
    fs_fcntl(fd, F_SETLK, &lock as *const LinuxFlock as u64, pid)
}

#[test]
fn a_flock_goes_with_the_last_descriptor_of_the_open_file() {
    init_bridge();
    let file = open(b"/lock", A);
    let theirs = open(b"/lock", B);
    // What a child has at `fork`: the same open file.
    let copy = dup_handle_for_fork(u64::from(file)).unwrap() as u32;
    fs_flock(file, LOCK_EX, A).unwrap();
    fs_close(file, A).unwrap();
    assert_eq!(fs_flock(theirs, TRY, B), Err(FsBridgeError::WouldBlock), "the copy still has it");
    close_exec_handles_for_pid(A, &[u64::from(copy)]);
    assert_eq!(fs_flock(theirs, TRY, B), Ok(0), "after the last descriptor");
    fs_flock(theirs, LOCK_UN, B).unwrap();

    let file = open(b"/lock", A);
    fs_flock(file, LOCK_EX, A).unwrap();
    close_exec_handles_for_pid(A, &[u64::from(file)]);
    assert_eq!(fs_flock(theirs, TRY, B), Ok(0), "after exec");
}

#[test]
fn record_locks_go_when_a_program_starts_another() {
    init_bridge();
    let file = open(b"/lock", A);
    let theirs = open(b"/lock", B);
    ask(file, A, F_WRLCK, 0, 10).unwrap();
    close_exec_handles_for_pid(A, &[u64::from(file)]);
    assert_eq!(ask(theirs, B, F_WRLCK, 0, 10), Ok(0));
}

#[test]
fn record_locks_are_split_and_replaced() {
    init_bridge();
    let file = open(b"/lock", A);
    let theirs = open(b"/lock", B);
    ask(file, A, F_WRLCK, 0, 100).unwrap();
    ask(file, A, F_UNLCK, 50, 1).unwrap();
    assert_eq!(ask(theirs, B, F_WRLCK, 0, 10), Err(FsBridgeError::WouldBlock), "what is before stays");
    assert_eq!(ask(theirs, B, F_WRLCK, 60, 10), Err(FsBridgeError::WouldBlock), "what is after stays");
    assert_eq!(ask(theirs, B, F_WRLCK, 50, 1), Ok(0), "what was given back is free");
    ask(theirs, B, F_UNLCK, 0, 0).unwrap();

    // A lock to read in the place of one to write, on a part of it.
    ask(file, A, F_RDLCK, 0, 10).unwrap();
    assert_eq!(ask(theirs, B, F_RDLCK, 0, 10), Ok(0));
    assert_eq!(ask(theirs, B, F_RDLCK, 10, 1), Err(FsBridgeError::WouldBlock));
    ask(theirs, B, F_UNLCK, 0, 0).unwrap();

    // The same lock asked again and again is one lock.
    for _ in 0..1000 {
        ask(file, A, F_WRLCK, 200, 10).unwrap();
        ask(file, A, F_WRLCK, 210, 10).unwrap();
    }
    ask(file, A, F_UNLCK, 0, 0).unwrap();
    assert_eq!(ask(theirs, B, F_WRLCK, 0, 0), Ok(0));
}
