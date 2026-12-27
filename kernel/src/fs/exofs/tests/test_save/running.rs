//! Programs that run while their file changes.

use super::super::test_catalog_v2_crash::teardown;
use crate::fs::exofs::syscall::object_fd::open_flags;
use crate::fs::exofs::syscall::object_store;
use crate::syscall::fs_bridge::{fs_close, fs_link, fs_open, fs_truncate, fs_unlink, FsBridgeError};
use super::support::{
    BS, PID, blob_of, bytes, commit, mkdir, open_rw, program_image, read, rename, start, write_fd,
    write_program,
};

#[test]
fn a_running_program_keeps_its_blocks_once_removed() {
    start();
    write_program("/prog", &bytes(1, 3 * BS));
    commit();
    let blob = blob_of("/prog");
    let _running = crate::fs::elf_loader_impl::cache::start_program(b"/prog").expect("start");
    fs_unlink(b"/prog", PID).expect("unlink");
    commit();
    commit();
    assert_eq!(object_store::load_blob_data_if_available(&blob).expect("read"), Some(bytes(1, 3 * BS)));
    teardown();
}

#[test]
fn a_new_version_of_a_running_program_is_the_one_started_next() {
    use crate::fs::elf_loader_impl::cache::start_program;
    start();
    mkdir("/bin");
    write_program("/bin/p", &bytes(1, 9000));
    let (first, _) = start_program(b"/bin/p").expect("start");
    assert_eq!(program_image(&first), bytes(1, 9000));
    // Replaced, changed in part, then shortened: three new versions.
    write_program("/bin/p", &bytes(2, 5000));
    let (second, _) = start_program(b"/bin/p").expect("start");
    assert_eq!(program_image(&second), bytes(2, 5000));
    let fd = open_rw("/bin/p");
    write_fd(fd, b"patch");
    fs_close(fd, PID).expect("close");
    let (third, _) = start_program(b"/bin/p").expect("start");
    let mut expected = bytes(2, 5000);
    expected[..5].copy_from_slice(b"patch");
    assert_eq!(program_image(&third), expected);
    fs_truncate(b"/bin/p", 100, PID).expect("truncate");
    let policy = crate::syscall::fs_bridge::blob_exec_policy_flags(&blob_of("/bin/p"));
    assert_ne!(policy & crate::syscall::fs_bridge::BLOB_EXEC_WRITTEN_RUNTIME, 0, "not a system program");
    let (fourth, _) = start_program(b"/bin/p").expect("start");
    assert_eq!(program_image(&fourth), expected[..100]);
    // Each running process still reads the version it was started with.
    commit();
    commit();
    for (program, image) in [(first, bytes(1, 9000)), (second, bytes(2, 5000)), (third, expected)] {
        assert_eq!(program_image(&program), image);
        let on_disk = object_store::load_blob_data_if_available(&program.blob_id).expect("disk read");
        assert_eq!(on_disk, Some(image));
    }
    teardown();
}

#[test]
fn a_program_that_has_ended_leaves_nothing() {
    use crate::fs::elf_loader_impl::cache::{is_running, start_program};
    start();
    mkdir("/bin");
    // More than there were places for all the programs of a day.
    for i in 0..1100u32 {
        write_program("/bin/p", &i.to_le_bytes());
        let (program, path) = start_program(b"/bin/../bin//p").expect("start");
        assert_eq!((program_image(&program), &path[..]), (i.to_le_bytes().to_vec(), &b"/bin/p"[..]));
        let blob = program.blob_id;
        assert!(is_running(&blob));
        drop(program);
        assert!(!is_running(&blob));
    }
    // Its file changes in place, and the next start sees it. It does not start while somebody writes it.
    let blob = blob_of("/bin/p");
    let fd = open_rw("/bin/p");
    write_fd(fd, b"next");
    assert_eq!(start_program(b"/bin/p").map(|_| ()), Err(crate::process::lifecycle::exec::ElfLoadError::Busy));
    fs_close(fd, PID).expect("close");
    let (program, _) = start_program(b"/bin/p").expect("start");
    assert_eq!((program_image(&program), program.blob_id), (b"next".to_vec(), blob));
    teardown();
}

#[test]
fn a_program_just_written_can_be_started_at_once() {
    use crate::fs::elf_loader_impl::cache::start_program;
    let dev = start();
    mkdir("/bin");
    commit();
    // Not saved yet: neither the file nor its name.
    write_program("/bin/p", &bytes(1, 9000));
    let (blob, _) = start_program(b"/bin/p").expect("start");
    assert_eq!(program_image(&blob), bytes(1, 9000));
    // If it cannot be saved it is refused, rather than started from something else.
    write_program("/bin/q", &bytes(2, 9000));
    dev.set_fail_flush(true);
    assert!(start_program(b"/bin/q").is_err());
    dev.set_fail_flush(false);
    assert!(start_program(b"/bin/none").is_err());
    teardown();
}

#[test]
fn a_running_program_with_two_names_cannot_be_changed() {
    use crate::fs::elf_loader_impl::cache::start_program;
    start();
    mkdir("/bin");
    write_program("/bin/p", &bytes(1, 9000));
    fs_link(b"/bin/p", b"/bin/l", PID).expect("link");
    let _running = start_program(b"/bin/p").expect("start");
    // Both names must keep leading to the same file, which cannot change.
    let flags = open_flags::O_RDWR | open_flags::O_TRUNC;
    assert_eq!(fs_open(b"/bin/l", flags, 0, PID), Err(FsBridgeError::TextBusy));
    assert_eq!(fs_truncate(b"/bin/p", 10, PID), Err(FsBridgeError::TextBusy));
    // Replacing one of the names, as installers do, works.
    write_program("/bin/new", &bytes(2, 5000));
    rename("/bin/new", "/bin/p");
    let (blob, _) = start_program(b"/bin/p").expect("start");
    assert_eq!(program_image(&blob), bytes(2, 5000));
    assert_eq!(read("/bin/l"), Some(bytes(1, 9000)));
    teardown();
}
