//! Only the entry of the parent says that something is a folder: a file that holds a list of names is a file.

use crate::fs::exofs::core::{BlobId, ObjectId};
use crate::fs::exofs::path::path_component::validate_component;
use crate::fs::exofs::path::path_index::PathIndex;
use crate::fs::exofs::syscall::attributes;
use crate::fs::exofs::syscall::object_fd::open_flags;

use super::super::{
    FsBridgeError, LinuxStat, PATH_INDEX_KIND_DIR, PATH_INDEX_KIND_FILE, STAT_MODE_FILE, STAT_MODE_MASK, fs_close,
    fs_fstat, fs_getdents64, fs_mkdir, fs_open, fs_read, fs_rename, fs_rmdir, fs_stat, fs_unlink, fs_write,
};
use super::support::init_bridge;

const PID: u32 = 61;

fn put(path: &[u8], content: &[u8]) {
    let flags = open_flags::O_CREAT | open_flags::O_RDWR | open_flags::O_TRUNC;
    let fd = fs_open(path, flags, 0o600, PID).unwrap() as u32;
    assert_eq!(fs_write(fd, content.as_ptr() as u64, content.len(), PID).unwrap(), content.len() as i64);
    fs_close(fd, PID).unwrap();
}

/// A list of names with one name, `door`, that leads to the content of `target`.
fn false_list(target: &[u8], kind: u8) -> Vec<u8> {
    let mut list = PathIndex::new(ObjectId([0; 32]));
    let name = validate_component(b"door").unwrap();
    list.insert(&name, ObjectId(BlobId::from_bytes_blake3(target).0), kind).unwrap();
    list.serialize().unwrap()
}

#[test]
fn a_file_that_holds_a_list_of_names_is_not_a_folder() {
    for kind in [PATH_INDEX_KIND_DIR, PATH_INDEX_KIND_FILE] {
        init_bridge();
        fs_mkdir(b"/t", 0o777, PID).unwrap();
        fs_mkdir(b"/t/closed", 0o700, PID).unwrap();
        put(b"/t/closed/secret", b"of the system");
        let secret = BlobId::from_bytes_blake3(b"/t/closed/secret");
        let before = attributes::get(&secret).unwrap();
        put(b"/t/fake", &false_list(b"/t/closed/secret", kind));

        let mut stat = LinuxStat::default();
        let buffer = &mut stat as *mut _ as u64;
        assert_eq!(fs_stat(b"/t/fake/door", buffer, PID), Err(FsBridgeError::NotDir));
        assert_eq!(fs_open(b"/t/fake/door", open_flags::O_RDONLY, 0, PID), Err(FsBridgeError::NotDir));
        assert_eq!(fs_open(b"/t/fake/new", open_flags::O_CREAT | open_flags::O_RDWR, 0o600, PID), Err(FsBridgeError::NotDir));
        assert_eq!(fs_mkdir(b"/t/fake/folder", 0o755, PID), Err(FsBridgeError::NotDir));
        assert_eq!(fs_unlink(b"/t/fake/door", PID), Err(FsBridgeError::NotDir));
        assert_eq!(fs_rename(b"/t/fake/door", b"/t/door", PID), Err(FsBridgeError::NotDir));
        assert_eq!(fs_rmdir(b"/t/fake", PID), Err(FsBridgeError::NotDir));
        assert_eq!(attributes::get(&secret).unwrap().mode, before.mode);

        // It is a file for every call that has it open.
        let fd = fs_open(b"/t/fake", open_flags::O_RDWR, 0, PID).unwrap() as u32;
        assert_eq!(fs_fstat(fd, buffer, PID), Ok(0));
        assert_eq!(stat.st_mode & STAT_MODE_MASK, STAT_MODE_FILE & STAT_MODE_MASK);
        let mut out = [0u8; 256];
        assert_eq!(fs_getdents64(fd, out.as_mut_ptr() as u64, out.len(), PID), Err(FsBridgeError::NotDir));
        assert!(fs_read(fd, out.as_mut_ptr() as u64, out.len(), PID).unwrap() > 0);
        assert_eq!(fs_write(fd, b"x".as_ptr() as u64, 1, PID), Ok(1));
        fs_close(fd, PID).unwrap();
        assert_eq!(fs_unlink(b"/t/fake", PID), Ok(0));
    }
}

#[test]
fn a_program_that_the_tree_does_not_lead_to_is_not_looked_for_elsewhere() {
    use crate::fs::elf_loader_impl::cache::resolve_program;
    use crate::syscall::fs_bridge::fs_symlink;

    init_bridge();
    fs_mkdir(b"/t", 0o777, PID).unwrap();
    put(b"/t/file", b"x");
    fs_symlink(b"/t/round", b"/t/round", PID).unwrap();
    assert!(resolve_program(b"/t/file").is_ok());
    for path in [&b"/t/file/program"[..], b"/t/round", b"/t/absent"] {
        assert!(resolve_program(path).is_err(), "{}", core::str::from_utf8(path).unwrap());
    }
}
