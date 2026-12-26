//! test_save.rs — What a user must find on disk after a save, with or without a
//! power cut. Everything goes through the real POSIX calls (`fs_bridge`) and the
//! real epoch commit, on a simulated disk.

extern crate alloc;

use alloc::boxed::Box;
use alloc::collections::{BTreeMap, BTreeSet};
use alloc::format;
use alloc::string::{String, ToString};
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, Ordering};

use super::support::{MockBlockDevice, OrderedOp};
use super::test_catalog_v2_crash::{
    assert_store_accounting, run_crash_matrix, setup_disk, simulate_reboot, teardown,
};
use crate::fs::exofs::cache::blob_cache::BLOB_CACHE;
use crate::fs::exofs::core::{BlobId, ExofsError};
use crate::fs::exofs::path::path_component::validate_component;
use crate::fs::exofs::recovery::boot_recovery::boot_recovery_sequence;
use crate::fs::exofs::syscall::attributes::{self, Attributes};
use crate::fs::exofs::syscall::blob_load;
use crate::fs::exofs::syscall::epoch_commit::{commit_current_epoch, current_epoch};
use crate::fs::exofs::syscall::object_fd::open_flags;
use crate::fs::exofs::syscall::object_store::{self, OBJECT_STORE};
use crate::syscall::fs_bridge::file_ops::copy_blob_to_user;
use crate::syscall::fs_bridge::path_ops::resolution::{load_path_index, path_entry};
use crate::syscall::fs_bridge::{
    fs_bridge_init, fs_chmod, fs_chown, fs_close, fs_fsync, fs_ftruncate, fs_link, fs_mkdir, fs_open, fs_pipe2, fs_read,
    fs_rename, fs_rmdir, fs_symlink, fs_sync, fs_truncate, fs_unlink, fs_write, upsert_times, FsBridgeError,
    LinuxTimespec,
};

const BS: usize = 4096;
const BLOCKS_16_MIB: usize = 4096;
const HEAP_END: u64 = 4094;
const DATA_START: u64 = 2048;
const PID: u32 = 7;
const KIND_DIR: u8 = 0;

// ─────────────────────────────────────────────────────────────────────────────
// Helpers
// ─────────────────────────────────────────────────────────────────────────────

fn start() -> Arc<MockBlockDevice> {
    let dev = setup_disk(BS as u32, BLOCKS_16_MIB);
    // SAFETY: only sets the "ready" flag; no other thread runs yet.
    unsafe { fs_bridge_init() };
    boot_recovery_sequence().expect("first boot");
    dev
}

/// `len` bytes that differ in every 512-byte sector and between versions.
fn bytes(tag: u8, len: usize) -> Vec<u8> {
    (0..len)
        .map(|i| tag.wrapping_mul(31) ^ (i as u8) ^ ((i / 512) as u8).wrapping_mul(7) | 1)
        .collect()
}

fn write_file(path: &str, data: &[u8]) {
    let flags = open_flags::O_RDWR | open_flags::O_CREAT | open_flags::O_TRUNC;
    let fd = fs_open(path.as_bytes(), flags, 0o644, PID).expect("open for write") as u32;
    if !data.is_empty() {
        let n = fs_write(fd, data.as_ptr() as u64, data.len(), PID).expect("write");
        assert_eq!(n as usize, data.len());
    }
    fs_close(fd, PID).expect("close");
}

/// A file that can be started.
fn write_program(path: &str, data: &[u8]) {
    write_file(path, data);
    crate::syscall::fs_bridge::fs_chmod(path.as_bytes(), 0o755, PID).expect("chmod");
}

/// As `write_file`, but nobody asks whether the disk has room: so do the pages that programs share.
fn write_unasked(path: &str, data: &[u8]) {
    write_file(path, &[]);
    blob_load::write_at(blob_of(path), 0, data).expect("write");
}

/// What a program gets when it creates a file. The file is there in any case.
fn try_to_write(path: &str, data: &[u8]) -> Result<(), FsBridgeError> {
    let flags = open_flags::O_RDWR | open_flags::O_CREAT;
    let fd = fs_open(path.as_bytes(), flags, 0o644, PID).expect("open for write") as u32;
    let written = fs_write(fd, data.as_ptr() as u64, data.len(), PID);
    fs_close(fd, PID).expect("close");
    written.map(|n| assert_eq!(n as usize, data.len()))
}

fn mkdir(path: &str) {
    fs_mkdir(path.as_bytes(), 0o755, PID).expect("mkdir");
}

fn rename(from: &str, to: &str) {
    fs_rename(from.as_bytes(), to.as_bytes(), PID).expect("rename");
}

/// One round of the write-back thread.
fn commit() {
    commit_current_epoch().expect("commit");
}

fn blob_content(blob: &BlobId) -> Option<Vec<u8>> {
    match BLOB_CACHE.get(blob) {
        Some(data) => Some(data.to_vec()),
        None => object_store::load_blob_data_if_available(blob).expect("disk read"),
    }
}

/// Content seen under a name, `None` if the name does not exist.
/// A name whose data is missing is a failure, never a `None`.
fn read(path: &str) -> Option<Vec<u8>> {
    match path_entry(path.as_bytes()) {
        Ok((blob, _)) => Some(blob_content(&blob).unwrap_or_else(|| panic!("{path}: name without data"))),
        Err(FsBridgeError::NotFound) => None,
        Err(e) => panic!("{path}: unreadable directory ({e:?})"),
    }
}

fn names(dir: &str) -> BTreeSet<String> {
    let index = load_path_index(dir.as_bytes())
        .unwrap_or_else(|e| panic!("directory {dir} unreadable: {e:?}"));
    index
        .entries()
        .iter()
        .map(|e| String::from_utf8(e.name_bytes().to_vec()).expect("utf-8 name"))
        .collect()
}

/// The whole tree: path -> content (`None` for a directory).
fn tree() -> BTreeMap<String, Option<Vec<u8>>> {
    // Creates the root of a blank disk, like any first access.
    path_entry(b"/").expect("root");
    let mut out = BTreeMap::new();
    let mut todo = vec![String::new()];
    while let Some(dir) = todo.pop() {
        let at = if dir.is_empty() { "/" } else { dir.as_str() };
        let index = load_path_index(at.as_bytes())
            .unwrap_or_else(|e| panic!("directory {at} unreadable: {e:?}"));
        for e in index.entries() {
            let path = format!("{dir}/{}", core::str::from_utf8(e.name_bytes()).expect("utf-8"));
            if e.kind == KIND_DIR {
                out.insert(path.clone(), None);
                todo.push(path);
            } else {
                let data = read(&path);
                assert!(data.is_some(), "{path}: listed but not found");
                out.insert(path, data);
            }
        }
    }
    out
}

/// Every block of the data area is accounted for exactly once, right after a boot. (The
/// boot itself retires the blobs of old epochs, so some blocks may be waiting.)
fn check_blocks_after_boot() {
    assert!(OBJECT_STORE.test_accounting_snapshot().active_writes.is_empty());
    assert_store_accounting(HEAP_END, false);
}

/// Blobs on the disk, without the list of rights and dates that is always there.
fn mapped_blobs() -> usize {
    let list = BlobId::from_bytes_blake3(b"exofs:attributes");
    let list = usize::from(object_store::lookup_mapping(&list).expect("lookup").is_some());
    OBJECT_STORE.test_accounting_snapshot().mappings.len() - list
}

fn blob_of(path: &str) -> BlobId {
    path_entry(path.as_bytes()).expect("entry").0
}

fn first_block_of(path: &str) -> u64 {
    object_store::lookup_mapping(&blob_of(path)).expect("lookup").expect("saved").base_lba
}

/// Runs `action` once, right after the first data block written by the next save.
fn during_next_save(dev: &MockBlockDevice, action: impl Fn() + Send + Sync + 'static) -> Arc<AtomicBool> {
    let fired = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&fired);
    dev.set_interleave_hook(move |op| {
        if matches!(op, OrderedOp::Write(lba, _) if lba >= DATA_START)
            && !flag.swap(true, Ordering::AcqRel)
        {
            action();
        }
    });
    fired
}

/// Saves once, then checks every power cut: the tree must be exactly the one
/// before or the one after.
fn check_every_cut(dev: &MockBlockDevice, change: impl FnOnce()) {
    commit();
    let before = tree();
    let image = dev.snapshot_storage();
    change();
    let after = tree();
    assert_ne!(before, after, "the change must be visible");
    dev.clear_ordered_log();
    commit();
    let ops = dev.take_ordered_log();
    let (mut old, mut new) = (0usize, 0usize);
    run_crash_matrix(dev, &image, &ops, BS, |model| {
        let now = tree();
        if now == before {
            old += 1;
        } else if now == after {
            new += 1;
        } else {
            let shape = |t: &BTreeMap<String, Option<Vec<u8>>>| -> Vec<String> {
                t.iter().map(|(p, d)| format!("{p}:{}", d.as_ref().map_or(0, |d| d.len()))).collect()
            };
            panic!("{model}: neither before nor after\n now {:?}\n before {:?}\n after {:?}", shape(&now), shape(&before), shape(&after));
        }
        check_blocks_after_boot();
    });
    assert!(old > 0 && new > 0, "both states must be reachable: {old} before, {new} after");
}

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
    use super::support::{close_fd, create_path, open_path_atomic};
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
    use super::support::{close_fd, open_path};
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
fn a_shared_mapping_keeps_the_blob_of_a_removed_file_reserved() {
    use crate::syscall::fs_bridge::SHARED_BLOB_FRAMES;
    start();
    write_file("/m", &bytes(1, 100));
    commit();
    let mapped = blob_of("/m");
    let _page = map_shared_page("/m", 0);
    fs_unlink(b"/m", PID).expect("unlink");
    commit();
    assert!(object_store::lookup_mapping(&mapped).expect("lookup").is_none());
    // Its pages are written back into the blob on every read: not to be reused.
    write_file("/m", &bytes(2, 100));
    assert_ne!(blob_of("/m"), mapped);
    SHARED_BLOB_FRAMES.lock().clear();
    teardown();
}

// ─────────────────────────────────────────────────────────────────────────────
// FS-16: the native calls see the same files as the POSIX calls
// ─────────────────────────────────────────────────────────────────────────────

fn blob_of_fd(fd: u32) -> BlobId {
    crate::fs::exofs::syscall::object_fd::OBJECT_TABLE.blob_id_of(fd).expect("open file")
}

#[test]
fn a_file_created_by_a_native_call_is_an_ordinary_file() {
    use super::support::{close_fd, create_path, open_path, write_at};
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
    use super::support::{close_fd, create_path, open_path, try_open_path, write_at};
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
    use super::support::{close_fd, open_dir, parse_dirents, readdir_fd};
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
    use super::support::{close_fd, open_dir, try_open_path, try_write_at};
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
    use super::support::delete_path;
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

// ─────────────────────────────────────────────────────────────────────────────
// FS-26: programs changed while they run
// ─────────────────────────────────────────────────────────────────────────────

type Running = alloc::sync::Arc<crate::fs::elf_loader_impl::cache::StartedProgram>;

fn program_image(program: &Running) -> Vec<u8> {
    program.image.bytes.to_vec()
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

// ─────────────────────────────────────────────────────────────────────────────
// FS-14: files changed through a shared mapping
// ─────────────────────────────────────────────────────────────────────────────

/// A page of a file as a program sees it after `mmap(MAP_SHARED)`.
#[repr(align(4096))]
struct Page([u8; 4096]);

/// What `mmap` does, except for the address space of the program. The page must live as
/// long as the test.
fn map_shared_page(path: &str, page_idx: u64) -> &'static mut Page {
    use crate::memory::core::{Frame, PhysAddr};
    use crate::syscall::fs_bridge::{SharedBlobPage, SHARED_BLOB_FRAMES};
    let mut page = Box::new(Page([0; 4096]));
    let content = read(path).expect("file");
    let start = (page_idx as usize * 4096).min(content.len());
    let end = (start + 4096).min(content.len());
    page.0[..end - start].copy_from_slice(&content[start..end]);
    let page = Box::leak(page);
    SHARED_BLOB_FRAMES.lock().add(SharedBlobPage {
        blob_id: blob_of(path),
        page_idx,
        frame: Frame::containing(PhysAddr::new(page.0.as_ptr() as u64)),
        first_mapper_pid: PID,
        multi_mapped: false,
        users: 1,
    });
    page
}

/// One round of the write-back thread, `has_dirty` check included.
fn write_back() {
    crate::fs::exofs::lifecycle::exofs_writeback_dirty().expect("write-back");
}

#[test]
fn a_change_made_through_a_shared_mapping_is_saved() {
    start();
    let mut expected = bytes(1, BS + 100);
    write_file("/m", &expected);
    commit();
    // Nobody reads the file after the change: the periodic save must find it.
    let first = map_shared_page("/m", 0);
    let second = map_shared_page("/m", 1);
    first.0[10] ^= 0xFF;
    second.0[99] ^= 0xFF;
    second.0[100] = 0xEE; // Past the end of the file: not part of it.
    expected[10] ^= 0xFF;
    expected[BS + 99] ^= 0xFF;
    write_back();
    simulate_reboot();
    assert_eq!(read("/m"), Some(expected));
    teardown();
}

#[test]
fn msync_and_sync_save_a_shared_mapping() {
    use crate::syscall::table::fs::system_misc::sys_msync;
    for (tag, msync) in [(1u8, true), (2, false)] {
        start();
        write_file("/m", &bytes(tag, 300));
        commit();
        let page = map_shared_page("/m", 0);
        page.0[0] ^= 0xFF;
        if msync {
            assert_eq!(sys_msync(page.0.as_ptr() as u64, 4096, 4, 0, 0, 0), 0);
        } else {
            fs_sync(PID).expect("sync");
        }
        let mut expected = bytes(tag, 300);
        expected[0] ^= 0xFF;
        simulate_reboot();
        assert_eq!(read("/m"), Some(expected));
        teardown();
    }
}

#[test]
fn msync_reports_a_failed_save() {
    use crate::syscall::table::fs::system_misc::sys_msync;
    let dev = start();
    write_file("/m", &bytes(1, 300));
    commit();
    let page = map_shared_page("/m", 0);
    page.0[0] ^= 0xFF;
    dev.set_fail_flush(true);
    assert!(sys_msync(page.0.as_ptr() as u64, 4096, 4, 0, 0, 0) < 0);
    dev.set_fail_flush(false);
    teardown();
}

#[test]
fn an_unreadable_mapped_file_does_not_stop_the_others() {
    let dev = start();
    for (name, tag) in [("/a", 1u8), ("/bad", 2), ("/z", 3)] {
        write_file(name, &bytes(tag, 300));
    }
    commit();
    let mut pages: Vec<_> = ["/a", "/bad", "/z"].into_iter().map(|p| map_shared_page(p, 0)).collect();
    pages.iter_mut().for_each(|page| page.0[0] ^= 0xFF);
    write_file("/other", &bytes(4, 300));
    let bad = first_block_of("/bad");
    forget_saved_content();
    dev.inject_failure(bad, 1, super::support::FailMode::FailRead);
    assert!(crate::fs::exofs::lifecycle::exofs_writeback_dirty().is_err(), "reported");
    dev.clear_failures();
    simulate_reboot();
    for (name, tag) in [("/a", 1u8), ("/z", 3)] {
        let mut expected = bytes(tag, 300);
        expected[0] ^= 0xFF;
        assert_eq!(read(name), Some(expected), "{name}");
    }
    assert_eq!(read("/other"), Some(bytes(4, 300)));
    assert_eq!(read("/bad"), Some(bytes(2, 300)));
    teardown();
}

#[test]
fn an_unchanged_shared_mapping_costs_nothing() {
    let dev = start();
    write_file("/m", &bytes(1, 300));
    commit();
    let _page = map_shared_page("/m", 0);
    let mut out = [0u8; 300];
    let fd = open_rw("/m");
    fs_read(fd, out.as_mut_ptr() as u64, 300, PID).expect("read");
    fs_close(fd, PID).expect("close");
    dev.clear_ordered_log();
    write_back();
    assert!(dev.take_ordered_log().is_empty(), "written although nothing changed");
    teardown();
}

#[test]
fn old_content_never_comes_back_through_a_shared_mapping() {
    start();
    write_file("/m", &bytes(1, 300));
    commit();
    let page = map_shared_page("/m", 0);
    // Shortened, then made longer: the new part is zero.
    let fd = open_rw("/m");
    fs_ftruncate(fd, 10, PID).expect("shrink");
    assert!(page.0[10..].iter().all(|&b| b == 0), "the program still sees the old end");
    fs_ftruncate(fd, 200, PID).expect("grow");
    fs_close(fd, PID).expect("close");
    let mut expected = bytes(1, 10);
    expected.resize(200, 0);
    write_back();
    assert_eq!(read("/m"), Some(expected.clone()));
    // Replaced by a shorter content.
    write_file("/m", b"new");
    let fd = open_rw("/m");
    fs_ftruncate(fd, 50, PID).expect("grow");
    fs_close(fd, PID).expect("close");
    let mut expected = b"new".to_vec();
    expected.resize(50, 0);
    write_back();
    simulate_reboot();
    assert_eq!(read("/m"), Some(expected));
    teardown();
}

// ─────────────────────────────────────────────────────────────────────────────
// FS-02: changes made while a save is running
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn a_file_changed_during_a_save_is_saved_by_the_next_one() {
    let dev = start();
    write_file("/f", &bytes(1, 2 * BS));
    commit();
    write_file("/f", &bytes(2, 2 * BS));
    let blob = blob_of("/f");
    let fired = during_next_save(&dev, move || {
        BLOB_CACHE.write_at(blob, 0, &bytes(3, 2 * BS)).expect("write during save");
    });
    commit();
    dev.clear_interleave_hook();
    assert!(fired.load(Ordering::Acquire));
    assert!(BLOB_CACHE.is_dirty(&blob), "the last version still has to be saved");
    commit();
    simulate_reboot();
    assert_eq!(read("/f"), Some(bytes(3, 2 * BS)));
    teardown();
}

#[test]
fn a_file_created_during_a_save_keeps_its_name() {
    let dev = start();
    mkdir("/d");
    commit();
    write_file("/d/x", &bytes(1, 100));
    let fired = during_next_save(&dev, || write_file("/d/y", &bytes(2, 100)));
    commit();
    dev.clear_interleave_hook();
    assert!(fired.load(Ordering::Acquire));
    commit();
    simulate_reboot();
    assert_eq!(names("/d"), BTreeSet::from(["x".to_string(), "y".to_string()]));
    assert_eq!(read("/d/y"), Some(bytes(2, 100)));
    teardown();
}

#[test]
fn a_file_changed_during_fsync_is_still_to_save() {
    let dev = start();
    write_file("/f", &bytes(1, 2 * BS));
    commit();
    let fd = fs_open(b"/f", open_flags::O_RDWR, 0, PID).expect("open") as u32;
    let v2 = bytes(2, 2 * BS);
    fs_write(fd, v2.as_ptr() as u64, v2.len(), PID).expect("write");
    let blob = blob_of("/f");
    during_next_save(&dev, move || {
        BLOB_CACHE.write_at(blob, 0, &bytes(3, 2 * BS)).expect("write during fsync");
    });
    fs_fsync(fd, true, PID).expect("fdatasync");
    dev.clear_interleave_hook();
    assert!(BLOB_CACHE.is_dirty(&blob));
    commit();
    simulate_reboot();
    assert_eq!(read("/f"), Some(bytes(3, 2 * BS)));
    teardown();
}

// ─────────────────────────────────────────────────────────────────────────────
// FS-03: several names for one file
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn removing_one_name_keeps_the_unsaved_content_under_the_other() {
    start();
    write_file("/a", &bytes(1, 100));
    commit();
    fs_link(b"/a", b"/l", PID).expect("link");
    write_file("/a", &bytes(2, 200));
    fs_unlink(b"/a", PID).expect("unlink");
    assert_eq!(read("/l"), Some(bytes(2, 200)));
    commit();
    commit();
    simulate_reboot();
    assert_eq!(read("/l"), Some(bytes(2, 200)));
    assert_eq!(read("/a"), None);
    teardown();
}

#[test]
fn a_link_made_before_a_reboot_still_protects_the_file() {
    start();
    mkdir("/d");
    write_file("/a", &bytes(1, 100));
    fs_link(b"/a", b"/d/l", PID).expect("link");
    commit();
    simulate_reboot();
    write_file("/a", &bytes(2, 200));
    fs_unlink(b"/a", PID).expect("unlink");
    assert_eq!(read("/d/l"), Some(bytes(2, 200)));
    commit();
    commit();
    simulate_reboot();
    assert_eq!(read("/d/l"), Some(bytes(2, 200)));
    teardown();
}

// ─────────────────────────────────────────────────────────────────────────────
// FS-04: sync and fsync
// ─────────────────────────────────────────────────────────────────────────────

/// `call` runs in a second thread while the first one is in the middle of a save.
/// Returns its result and the disk image at the moment it returned.
fn call_during_a_save(
    dev: &Arc<MockBlockDevice>,
    call: impl Fn() -> Result<i64, FsBridgeError> + Send + Sync + 'static,
) -> (Result<i64, FsBridgeError>, Vec<u8>) {
    let call = Arc::new(call);
    let worker = Arc::new(spin::Mutex::new(None));
    let (w, d) = (Arc::clone(&worker), Arc::clone(dev));
    let fired = during_next_save(dev, move || {
        let (call, d) = (Arc::clone(&call), Arc::clone(&d));
        *w.lock() = Some(std::thread::spawn(move || {
            let r = call();
            (r, d.snapshot_storage())
        }));
        // Leave the other thread time to reach the call while the save is running.
        std::thread::sleep(std::time::Duration::from_millis(150));
    });
    commit();
    assert!(fired.load(Ordering::Acquire));
    let handle = worker.lock().take().expect("thread started");
    let out = handle.join().expect("thread");
    dev.clear_interleave_hook();
    out
}

#[test]
fn sync_during_a_save_returns_only_once_saved() {
    let dev = start();
    write_file("/a", &bytes(1, 2 * BS));
    let (r, image) = call_during_a_save(&dev, || {
        write_file("/b", &bytes(2, 100));
        fs_sync(PID)
    });
    assert_eq!(r, Ok(0));
    dev.restore_storage(&image);
    simulate_reboot();
    assert_eq!(read("/b"), Some(bytes(2, 100)), "sync said it was saved");
    teardown();
}

#[test]
fn fsync_during_a_save_returns_only_once_saved() {
    for data_only in [false, true] {
        let dev = start();
        write_file("/a", &bytes(1, 2 * BS));
        let (r, image) = call_during_a_save(&dev, move || {
            let fd = fs_open(b"/b", open_flags::O_RDWR | open_flags::O_CREAT, 0o644, PID)? as u32;
            let data = bytes(2, 100);
            fs_write(fd, data.as_ptr() as u64, data.len(), PID)?;
            fs_fsync(fd, data_only, PID)
        });
        assert_eq!(r, Ok(0));
        dev.restore_storage(&image);
        simulate_reboot();
        assert_eq!(read("/b"), Some(bytes(2, 100)), "fsync(data_only={data_only}) said it was saved");
        teardown();
    }
}

#[test]
fn fsync_of_a_new_file_saves_its_name_too() {
    for data_only in [false, true] {
        let dev = start();
        mkdir("/d");
        let fd = fs_open(b"/d/n", open_flags::O_RDWR | open_flags::O_CREAT, 0o644, PID).expect("open") as u32;
        let data = bytes(1, 100);
        fs_write(fd, data.as_ptr() as u64, data.len(), PID).expect("write");
        assert_eq!(fs_fsync(fd, data_only, PID), Ok(0));
        let image = dev.snapshot_storage();
        dev.restore_storage(&image);
        simulate_reboot();
        assert_eq!(read("/d/n"), Some(bytes(1, 100)), "data_only={data_only}");
        teardown();
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// FS-05: disk full
// ─────────────────────────────────────────────────────────────────────────────

/// Free blocks left in the data area.
fn free_blocks() -> u64 {
    let snap = OBJECT_STORE.test_accounting_snapshot();
    let listed: u64 = snap.free_extents.iter().map(|&(_, n)| n).sum();
    listed + HEAP_END - snap.next_lba.max(DATA_START)
}

#[test]
fn a_file_too_big_for_the_disk_does_not_stop_the_others() {
    start();
    mkdir("/d");
    write_file("/d/old", &bytes(9, 100));
    commit();
    write_unasked("/d/huge", &bytes(1, 2100 * BS));
    write_file("/d/old", &bytes(8, 200));
    for i in 0..20u8 {
        write_file(&format!("/d/p{i}"), &bytes(i, 100));
    }
    assert_eq!(commit_current_epoch().err(), Some(ExofsError::NoSpace));
    assert_store_accounting(HEAP_END, false);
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

#[test]
fn an_update_that_does_not_fit_keeps_the_old_version() {
    start();
    write_file("/big", &bytes(1, 1200 * BS));
    commit();
    write_unasked("/big", &bytes(2, 1200 * BS));
    assert_eq!(commit_current_epoch().err(), Some(ExofsError::NoSpace));
    assert_eq!(fs_sync(PID), Err(FsBridgeError::NoSpace), "sync must report it");
    assert_store_accounting(HEAP_END, false);
    simulate_reboot();
    assert_eq!(read("/big"), Some(bytes(1, 1200 * BS)));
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
        if commit_current_epoch().is_err() {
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
    assert_store_accounting(HEAP_END, false);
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
    let left = free_blocks() as usize;
    assert!(object_store::persist_blob_data_if_disk(BlobId([0x5A; 32]), &vec![7u8; (left - 6) * BS], true).expect("fill"));
    write_file("/conf", &bytes(2, 100));
    commit();
    simulate_reboot();
    assert_eq!(read("/conf"), Some(bytes(2, 100)));
    write_unasked("/more", &bytes(3, 100));
    assert_eq!(commit_current_epoch().err(), Some(ExofsError::NoSpace), "but nothing can be added");
    teardown();
}

/// A program learns that its file does not fit while it writes it, and whatever was accepted is kept.
#[test]
fn a_write_that_the_disk_cannot_take_is_refused_at_once() {
    start();
    mkdir("/d");
    let (mut kept, mut refused) = (BTreeMap::new(), 0);
    for n in 0..200u32 {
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
    // One more byte in a file that has filled its last block needs a new version of it.
    let (path, data) = kept.last_key_value().expect("files");
    assert_eq!(fs_truncate(path.as_bytes(), 3000 * BS as u64, PID), Err(FsBridgeError::NoSpace));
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
        // More than half of the disk each time, and nobody calls `sync`.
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

/// A content is in one piece on the disk. Enough blocks here and there are no room for a large file: the
/// program is told while it writes, not by a `sync` that comes later, or never.
#[test]
fn a_disk_in_pieces_refuses_what_has_no_place() {
    start();
    mkdir("/d");
    let name = |i: usize| format!("/d/f{i}");
    for i in 0..60 {
        write_file(&name(i), &bytes(i as u8, 32 * BS));
    }
    commit();
    (0..60).step_by(2).for_each(|i| drop(fs_unlink(name(i).as_bytes(), PID).expect("unlink")));
    commit();
    commit();
    assert!(free_blocks() > 900, "{} blocks left", free_blocks());
    assert_eq!(try_to_write("/d/large", &bytes(99, 500 * BS)), Err(FsBridgeError::NoSpace));
    assert_eq!(read("/d/large"), Some(vec![]));
    let fitting = (100..130).filter(|&i| try_to_write(&name(i), &bytes(i as u8, 32 * BS)).is_ok()).count();
    assert!(fitting >= 28, "{fitting} files in 30 holes");
    commit();
    simulate_reboot();
    let kept = (100..130).filter(|&i| read(&name(i)) == Some(bytes(i as u8, 32 * BS))).count();
    assert_eq!(kept, fitting);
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
                    commit_current_epoch().unwrap_or_else(|error| panic!("seed {seed}, step {step}: {error:?}"));
                }
                _ => {
                    let blocks = if random(4) == 0 { random(300) } else { random(40) } as usize;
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
        commit_current_epoch().unwrap_or_else(|error| panic!("seed {seed}, at the end: {error:?}"));
        assert!(files.len() > 10, "seed {seed}: {} files", files.len());
        assert_store_accounting(HEAP_END, false);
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
    assert_eq!(before.f_blocks, HEAP_END - DATA_START);
    commit();
    assert!(told(()).f_bfree <= before.f_bfree && told(()).f_bfree + 8 > before.f_bfree);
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
    let filler = BlobId([0x5A; 32]);
    let left = free_blocks() as usize;
    assert!(object_store::persist_blob_data_if_disk(filler, &vec![7u8; left * BS], true).expect("fill"));
    assert_eq!(free_blocks(), 0);

    fs_unlink(b"/d/a", PID).expect("unlink on a full disk");
    commit_current_epoch().expect("the removed file makes room for the save");
    assert!(free_blocks() >= 90, "space given back: {}", free_blocks());
    assert_store_accounting(HEAP_END, false);
    simulate_reboot();
    assert_eq!(names("/d"), BTreeSet::from(["b".to_string()]));
    assert_eq!(read("/d/b"), Some(bytes(2, 100 * BS)));
    teardown();
}

// ─────────────────────────────────────────────────────────────────────────────
// FS-06: removed files give their space back
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn removed_files_give_their_space_back() {
    start();
    mkdir("/d");
    commit();
    let (blobs, free) = (mapped_blobs(), free_blocks());
    for i in 0..20u8 {
        write_file(&format!("/d/g{i}"), &bytes(i, 10 * BS));
    }
    mkdir("/d/sub");
    commit();
    assert!(mapped_blobs() >= blobs + 21);
    for i in 0..20u8 {
        fs_unlink(format!("/d/g{i}").as_bytes(), PID).expect("unlink");
    }
    fs_rmdir(b"/d/sub", PID).expect("rmdir");
    // Two saves: the epoch blobs of older commits come and go as well.
    commit();
    commit();
    assert!(mapped_blobs() <= blobs + 6, "{} blobs left, {blobs} before", mapped_blobs());
    assert!(free_blocks() + 12 >= free, "{} free, {free} before", free_blocks());
    assert_store_accounting(HEAP_END, false);
    simulate_reboot();
    assert_eq!(names("/d"), BTreeSet::new());
    teardown();
}

#[test]
fn an_open_file_keeps_its_content_until_closed() {
    start();
    write_file("/a", &bytes(1, 3 * BS));
    commit();
    let fd = fs_open(b"/a", open_flags::O_RDWR, 0, PID).expect("open") as u32;
    let blob = blob_of("/a");
    fs_unlink(b"/a", PID).expect("unlink");
    commit();
    commit();
    let mut out = vec![0u8; 3 * BS];
    assert_eq!(fs_read(fd, out.as_mut_ptr() as u64, out.len(), PID).expect("read"), 3 * BS as i64);
    assert_eq!(out, bytes(1, 3 * BS));
    assert!(object_store::lookup_mapping(&blob).expect("lookup").is_some());
    fs_close(fd, PID).expect("close");
    write_file("/other", &bytes(2, 10));
    commit();
    assert!(object_store::lookup_mapping(&blob).expect("lookup").is_none(), "freed after close");
    teardown();
}

#[test]
fn a_removed_file_still_open_by_a_native_call_keeps_its_blocks() {
    use super::support::{close_fd, open_path};
    start();
    let data = bytes(4, 5 * BS);
    write_file("/a", &data);
    commit();
    let blob = blob_of("/a");
    let fd = open_path("/a", open_flags::O_RDONLY);
    fs_unlink(b"/a", PID).expect("unlink");
    commit();
    forget_saved_content();
    assert_eq!(blob_content(&blob), Some(data));
    close_fd(fd);
    forget_saved_content();
    commit();
    assert!(object_store::lookup_mapping(&blob).unwrap().is_none(), "freed once closed");
    teardown();
}

/// Removes more open files than the system can remember for one program (256): the
/// others must still give their space back once closed.
fn remove_too_many_open_files(saved_before: bool) {
    start();
    let files = crate::syscall::fs_bridge::MAX_DEFERRED_UNLINKS_PER_PID + 5;
    let mut fds = Vec::new();
    for i in 0..files {
        write_file(&format!("/f{i}"), &bytes(i as u8, 100));
        fds.push(open_rw(&format!("/f{i}")));
    }
    if saved_before {
        commit();
    }
    let refused = (0..files).filter(|i| fs_unlink(format!("/f{i}").as_bytes(), PID).is_err()).count();
    assert_eq!(refused, 5);
    assert!(names("/").is_empty());
    commit();
    for fd in fds {
        fs_close(fd, PID).expect("close");
    }
    commit();
    commit();
    assert!(mapped_blobs() <= 1 + 6, "{} blobs left", mapped_blobs());
    teardown();
}

#[test]
fn a_file_removed_while_in_use_is_freed_after_a_restart() {
    use crate::fs::elf_loader_impl::cache::start_program;
    for cut in [false, true] {
        let dev = start();
        write_file("/open", &bytes(1, 5 * BS));
        write_program("/prog", &bytes(2, 5 * BS));
        write_file("/kept", &bytes(3, 5 * BS));
        commit();
        commit();
        let blobs = [blob_of("/open"), blob_of("/prog")];
        let _fd = open_rw("/open");
        let running = start_program(b"/prog").expect("start");
        fs_unlink(b"/open", PID).expect("unlink");
        fs_unlink(b"/prog", PID).expect("unlink");
        commit();
        for blob in &blobs {
            assert!(object_store::lookup_mapping(blob).unwrap().is_some(), "still in use");
        }
        if cut {
            // The next save is lost: what the previous one recorded is enough.
            let image = dev.snapshot_storage();
            write_file("/kept", b"lost");
            commit();
            dev.restore_storage(&image);
        }
        drop(running);
        simulate_reboot();
        assert_eq!(read("/kept"), Some(bytes(3, 5 * BS)));
        write_file("/x", b"any change");
        commit();
        for blob in &blobs {
            assert!(object_store::lookup_mapping(blob).unwrap().is_none(), "freed");
        }
        commit();
        // The root, two files, and at most three epochs: the record itself is gone too.
        assert!(mapped_blobs() <= 1 + 2 + 6, "{} blobs", mapped_blobs());
        simulate_reboot();
        assert_eq!(names("/"), BTreeSet::from(["kept".to_string(), "x".to_string()]));
        teardown();
    }
}

#[test]
fn too_many_removed_open_files_are_freed_once_closed() {
    remove_too_many_open_files(true);
}

#[test]
fn too_many_removed_open_files_never_saved_are_freed_once_closed() {
    remove_too_many_open_files(false);
}

#[test]
fn a_failed_save_does_not_forget_what_was_removed() {
    use super::support::FailMode;
    let flush = |dev: &MockBlockDevice| dev.set_fail_flush(true);
    let data = |dev: &MockBlockDevice| dev.inject_failure(DATA_START, HEAP_END - DATA_START, FailMode::FailWrite);
    // The error comes after, or before, the removal is visible in RAM.
    for fail in [&flush as &dyn Fn(&MockBlockDevice), &data] {
        let dev = start();
        write_file("/a", &bytes(1, 5 * BS));
        commit();
        let blob = blob_of("/a");
        fs_unlink(b"/a", PID).expect("unlink");
        fail(&dev);
        assert!(commit_current_epoch().is_err());
        dev.set_fail_flush(false);
        dev.clear_failures();
        commit();
        assert!(object_store::lookup_mapping(&blob).unwrap().is_none(), "still on disk");
        simulate_reboot();
        assert!(object_store::lookup_mapping(&blob).unwrap().is_none(), "back after a reboot");
        teardown();
    }
}

#[test]
fn the_last_name_frees_the_file_not_the_first() {
    start();
    write_file("/a", &bytes(1, 5 * BS));
    fs_link(b"/a", b"/l", PID).expect("link");
    commit();
    let blob = blob_of("/l");
    fs_unlink(b"/a", PID).expect("unlink a");
    commit();
    assert!(object_store::lookup_mapping(&blob).expect("lookup").is_some());
    assert_eq!(read("/l"), Some(bytes(1, 5 * BS)));
    fs_unlink(b"/l", PID).expect("unlink l");
    commit();
    assert!(object_store::lookup_mapping(&blob).expect("lookup").is_none());
    teardown();
}

#[test]
fn replacing_a_file_by_rename_frees_the_old_one() {
    start();
    write_file("/conf", &bytes(1, 5 * BS));
    commit();
    let old = blob_of("/conf");
    write_file("/conf.tmp", &bytes(2, 100));
    rename("/conf.tmp", "/conf");
    commit();
    assert!(object_store::lookup_mapping(&old).expect("lookup").is_none());
    assert_eq!(read("/conf"), Some(bytes(2, 100)));
    teardown();
}

#[test]
fn the_garbage_collector_never_removes_a_file_that_has_a_name() {
    use crate::fs::exofs::syscall::gc_trigger::{run_gc_two_phase, GC_TOMBSTONE_MAGIC};
    let dev = start();
    mkdir("/d");
    // A user file may start with any bytes, including the mark of a deleted object.
    let mut data = GC_TOMBSTONE_MAGIC.to_le_bytes().to_vec();
    data.extend_from_slice(&bytes(1, 3000));
    write_file("/d/photo", &data);
    commit();
    commit();
    commit();
    let blob = blob_of("/d/photo");
    let directory = blob_of("/d");
    let list = first_block_of("/d");
    // The file is in the cache, the list of its directory is not any more.
    fs_close(open_rw("/d/photo"), PID).expect("close");
    BLOB_CACHE.invalidate(&directory);
    run_gc_two_phase(current_epoch() - 2).expect("collector");
    assert_eq!(read("/d/photo"), Some(data.clone()));
    // The list cannot be read: the name may be there, nothing is removed.
    BLOB_CACHE.invalidate(&directory);
    dev.inject_failure(list, 1, super::support::FailMode::FailRead);
    let _ = run_gc_two_phase(current_epoch() - 2);
    dev.clear_failures();
    assert_eq!(read("/d/photo"), Some(data.clone()));
    // Without a name, it is really garbage.
    let nameless = BlobId([0x77; 32]);
    BLOB_CACHE.insert_dirty(nameless, data).expect("insert");
    commit();
    run_gc_two_phase(current_epoch() - 2).expect("collector");
    assert!(object_store::lookup_mapping(&nameless).unwrap().is_none());
    assert!(object_store::lookup_mapping(&blob).unwrap().is_some());
    teardown();
}

#[test]
fn an_unreadable_directory_blocks_every_removal() {
    // A name may hide in the directory nobody can read: free nothing.
    let dev = start();
    mkdir("/bad");
    write_file("/bad/n", &bytes(1, 10));
    write_file("/a", &bytes(2, 10));
    commit();
    let mut block = dev.snapshot_storage();
    let at = first_block_of("/bad") as usize * BS;
    block[at] ^= 0xFF;
    let blob = blob_of("/a");
    dev.restore_storage(&block);
    simulate_reboot();
    fs_unlink(b"/a", PID).expect("unlink");
    commit();
    assert!(object_store::lookup_mapping(&blob).expect("lookup").is_some());
    teardown();
}

// ─────────────────────────────────────────────────────────────────────────────
// FS-07: pipes and sockets are not files
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn pipes_never_reach_the_disk() {
    start();
    mkdir("/d");
    commit();
    commit();
    let before = mapped_blobs();
    let mut readers = Vec::new();
    for i in 0..10u8 {
        let mut fds = [0u32; 2];
        fs_pipe2(fds.as_mut_ptr() as u64, 0, PID).expect("pipe");
        let data = bytes(i, 500);
        fs_write(fds[1], data.as_ptr() as u64, data.len(), PID).expect("write pipe");
        readers.push(fds[0]);
    }
    write_file("/d/x", &bytes(1, 10));
    commit();
    commit();
    assert!(mapped_blobs() <= before + 3, "{} blobs, {before} before", mapped_blobs());
    // Memory pressure must not drop what is still in a pipe.
    BLOB_CACHE.evict_n(1000);
    for (i, fd) in readers.iter().enumerate() {
        let mut out = vec![0u8; 500];
        assert_eq!(fs_read(*fd, out.as_mut_ptr() as u64, 500, PID).expect("read pipe"), 500);
        assert_eq!(out, bytes(i as u8, 500));
    }
    teardown();
}

// ─────────────────────────────────────────────────────────────────────────────
// FS-08: large saves
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn a_save_of_1500_files_succeeds() {
    let dev = start();
    mkdir("/d");
    commit();
    for i in 0..1500u32 {
        write_file(&format!("/d/f{i}"), &i.to_le_bytes());
    }
    let epoch = current_epoch();
    commit_current_epoch().expect("large commit");
    assert!(current_epoch() > epoch);
    assert!(BLOB_CACHE.dirty_ids().is_empty());
    let image = dev.snapshot_storage();
    dev.restore_storage(&image);
    simulate_reboot();
    assert_eq!(names("/d").len(), 1500);
    for i in 0..1500u32 {
        assert_eq!(read(&format!("/d/f{i}")), Some(i.to_le_bytes().to_vec()));
    }
    teardown();
}

// ─────────────────────────────────────────────────────────────────────────────
// FS-09, FS-10, FS-11: every power cut leaves the state before or after
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn cut_while_adding_a_file() {
    // Several names, so the directory sorts before and after the file.
    for k in 0..6 {
        let dev = start();
        let d = format!("/dir{k}");
        mkdir(&d);
        write_file(&format!("{d}/old"), &bytes(1, 100));
        check_every_cut(&dev, || write_file(&format!("{d}/new"), &bytes(2, 3 * BS + 5)));
        teardown();
    }
}

#[test]
fn cut_while_removing_a_file() {
    let dev = start();
    mkdir("/d");
    write_file("/d/a", &bytes(1, 2 * BS));
    write_file("/d/b", &bytes(2, 100));
    check_every_cut(&dev, || {
        fs_unlink(b"/d/a", PID).expect("unlink");
    });
    teardown();
}

#[test]
fn cut_while_rewriting_a_file() {
    for (old, new) in [(3 * BS, 3 * BS), (3 * BS, 100), (100, 3 * BS), (3 * BS, 0)] {
        let dev = start();
        write_file("/f", &bytes(1, old));
        check_every_cut(&dev, || write_file("/f", &bytes(2, new)));
        teardown();
    }
}

#[test]
fn cut_while_moving_a_file_between_directories() {
    for k in 0..6 {
        let dev = start();
        let (a, b) = (format!("/src{k}"), format!("/dst{k}"));
        mkdir(&a);
        mkdir(&b);
        write_file(&format!("{a}/f"), &bytes(1, 100));
        check_every_cut(&dev, || rename(&format!("{a}/f"), &format!("{b}/f")));
        teardown();
    }
}

#[test]
fn cut_while_replacing_a_file_by_rename() {
    let dev = start();
    write_file("/conf", &bytes(1, 100));
    write_file("/conf.tmp", &bytes(2, 200));
    check_every_cut(&dev, || rename("/conf.tmp", "/conf"));
    teardown();
}

#[test]
fn cut_while_renaming_a_directory() {
    let dev = start();
    mkdir("/x");
    write_file("/x/f", &bytes(1, 100));
    check_every_cut(&dev, || rename("/x", "/y"));
    teardown();
}

#[test]
fn cut_with_a_directory_of_several_blocks() {
    let long = |i: u32| format!("/d/a-long-enough-file-name-to-fill-the-list-{i:04}");
    for add in [true, false] {
        let dev = start();
        mkdir("/d");
        // Header 148 + n * (44 + 47): 43 names fill one block, 44 need two.
        for i in 0..if add { 43 } else { 44 } {
            write_file(&long(i), &[]);
        }
        check_every_cut(&dev, || {
            if add {
                write_file(&long(43), &[]);
            } else {
                fs_unlink(long(43).as_bytes(), PID).expect("unlink");
            }
        });
        teardown();
    }
}

#[test]
fn cut_during_fsync() {
    let dev = start();
    write_file("/f", &bytes(1, 2 * BS));
    write_file("/g", &bytes(5, 100));
    commit();
    let image = dev.snapshot_storage();
    let fd = fs_open(b"/f", open_flags::O_RDWR, 0, PID).expect("open") as u32;
    let v2 = bytes(2, 2 * BS);
    fs_write(fd, v2.as_ptr() as u64, v2.len(), PID).expect("write");
    dev.clear_ordered_log();
    fs_fsync(fd, false, PID).expect("fsync");
    let ops = dev.take_ordered_log();
    run_crash_matrix(&dev, &image, &ops, BS, |model| {
        let f = read("/f").expect("f exists");
        assert!(f == bytes(1, 2 * BS) || f == v2, "{model}: mixed content");
        assert_eq!(read("/g"), Some(bytes(5, 100)));
        check_blocks_after_boot();
    });
    teardown();
}

#[test]
fn cut_with_a_large_file_in_the_same_save() {
    // In order only: more writes between two flushes than the reordering model accepts.
    for k in 0..4 {
        let dev = start();
        let d = format!("/dir{k}");
        mkdir(&d);
        write_file(&format!("{d}/old"), &bytes(1, 100));
        commit();
        let before = tree();
        let image = dev.snapshot_storage();
        write_file(&format!("{d}/big"), &bytes(2, 40 * BS));
        let after = tree();
        dev.clear_ordered_log();
        commit();
        let ops = dev.take_ordered_log();
        let mut img = image.clone();
        for op in &ops {
            if let OrderedOp::Write(lba, data) = op {
                let at = *lba as usize * BS;
                img[at..at + BS].copy_from_slice(data);
            }
            dev.restore_storage(&img);
            simulate_reboot();
            let now = tree();
            assert!(now == before || now == after, "neither before nor after");
        }
        teardown();
    }
}

#[test]
fn a_second_cut_while_saving_after_the_first() {
    let dev = start();
    mkdir("/d");
    write_file("/d/a", &bytes(1, 100));
    commit();
    let image = dev.snapshot_storage();
    write_file("/d/b", &bytes(2, 2 * BS));
    dev.clear_ordered_log();
    commit();
    let first = dev.take_ordered_log();
    let mut img = image;
    for op in &first {
        if let OrderedOp::Write(lba, data) = op {
            let at = *lba as usize * BS;
            img[at..at + BS].copy_from_slice(data);
        }
        dev.restore_storage(&img);
        simulate_reboot();
        check_every_cut(&dev, || write_file("/d/c", &bytes(3, BS + 1)));
    }
    teardown();
}

// ─────────────────────────────────────────────────────────────────────────────
// FS-18: files leaving the cache while they are open
// ─────────────────────────────────────────────────────────────────────────────

/// What the cache does when it needs room: everything already saved leaves it.
fn forget_saved_content() {
    BLOB_CACHE.evict_n(BLOB_CACHE.n_entries());
}

fn open_rw(path: &str) -> u32 {
    fs_open(path.as_bytes(), open_flags::O_RDWR, 0, PID).expect("open") as u32
}

fn write_fd(fd: u32, data: &[u8]) {
    let n = fs_write(fd, data.as_ptr() as u64, data.len(), PID).expect("write");
    assert_eq!(n as usize, data.len());
}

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

/// Runs `work(0)`, `work(1)`… each in its own thread, with saves and evictions going on.
fn together(programs: u32, work: impl Fn(u32) + Send + Sync + 'static) {
    let work = Arc::new(work);
    let stop = Arc::new(AtomicBool::new(false));
    let stopped = Arc::clone(&stop);
    let system = std::thread::spawn(move || {
        while !stopped.load(Ordering::Acquire) {
            match commit_current_epoch() {
                Ok(_) | Err(ExofsError::CommitInProgress) => {}
                Err(e) => panic!("commit: {e:?}"),
            }
            forget_saved_content();
            std::thread::yield_now();
        }
    });
    let running: Vec<_> = (0..programs)
        .map(|n| {
            let work = Arc::clone(&work);
            std::thread::spawn(move || work(n))
        })
        .collect();
    let results: Vec<_> = running.into_iter().map(|t| t.join()).collect();
    stop.store(true, Ordering::Release);
    system.join().expect("system");
    for result in results {
        result.expect("program");
    }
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

/// Small deterministic generator: a failing seed can be replayed.
struct Rng(u64);

impl Rng {
    fn next(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 16) as usize % n
    }
}

/// The same tree kept by the simplest possible code. Files are shared by links.
#[derive(Clone, Default)]
struct Model {
    names: BTreeMap<String, Node>,
    files: Vec<Vec<u8>>,
}

#[derive(Clone, Copy, PartialEq)]
enum Node {
    Dir,
    File(usize),
}

impl Model {
    fn tree(&self) -> BTreeMap<String, Option<Vec<u8>>> {
        self.names
            .iter()
            .map(|(p, n)| match n {
                Node::Dir => (p.clone(), None),
                Node::File(i) => (p.clone(), Some(self.files[*i].clone())),
            })
            .collect()
    }

    fn pick(&self, rng: &mut Rng, dir: bool) -> Option<String> {
        let all: Vec<&String> =
            self.names.iter().filter(|(_, n)| (**n == Node::Dir) == dir).map(|(p, _)| p).collect();
        (!all.is_empty()).then(|| all[rng.next(all.len())].clone())
    }

    fn new_path(&self, rng: &mut Rng) -> String {
        let parent = if rng.next(3) == 0 { None } else { self.pick(rng, true) };
        format!("{}/n{}", parent.unwrap_or_default(), rng.next(12))
    }

    /// One random operation, applied to the model and to the kernel.
    fn step(&mut self, rng: &mut Rng) {
        match rng.next(10) {
            0 | 1 => {
                let p = self.new_path(rng);
                if !self.names.contains_key(&p) {
                    mkdir(&p);
                    self.names.insert(p, Node::Dir);
                }
            }
            2 | 3 | 4 => {
                let p = if rng.next(2) == 0 { self.pick(rng, false) } else { None }
                    .unwrap_or_else(|| self.new_path(rng));
                if self.names.get(&p) == Some(&Node::Dir) {
                    return;
                }
                let data = bytes(rng.next(255) as u8, [0, 1, 300, BS, BS + 1, 3 * BS][rng.next(6)]);
                write_file(&p, &data);
                match self.names.get(&p) {
                    Some(Node::File(i)) => self.files[*i] = data,
                    _ => {
                        self.files.push(data);
                        self.names.insert(p, Node::File(self.files.len() - 1));
                    }
                }
            }
            5 => {
                if let Some(p) = self.pick(rng, false) {
                    fs_unlink(p.as_bytes(), PID).expect("unlink");
                    self.names.remove(&p);
                }
            }
            6 => {
                if let Some(p) = self.pick(rng, true) {
                    let empty = !self.names.keys().any(|k| k.starts_with(&format!("{p}/")));
                    assert_eq!(fs_rmdir(p.as_bytes(), PID).is_ok(), empty, "rmdir {p}");
                    if empty {
                        self.names.remove(&p);
                    }
                }
            }
            7 => {
                if let Some(p) = self.pick(rng, false) {
                    let to = self.new_path(rng);
                    if !self.names.contains_key(&to) {
                        fs_link(p.as_bytes(), to.as_bytes(), PID).expect("link");
                        let node = self.names[&p];
                        self.names.insert(to, node);
                    }
                }
            }
            _ => {
                let dir = rng.next(3) == 0;
                let Some(from) = self.pick(rng, dir) else { return };
                let to = self.new_path(rng);
                if to == from || to.starts_with(&format!("{from}/")) {
                    return;
                }
                let node = self.names[&from];
                match self.names.get(&to) {
                    None => {}
                    // Replacing a file by another file; two names of one file stay as they are.
                    Some(Node::File(i)) if !dir && node != Node::File(*i) => {}
                    _ => return,
                }
                rename(&from, &to);
                let moved: Vec<(String, Node)> = self
                    .names
                    .iter()
                    .filter(|(p, _)| **p == from || p.starts_with(&format!("{from}/")))
                    .map(|(p, n)| (p.clone(), *n))
                    .collect();
                for (p, n) in moved {
                    self.names.remove(&p);
                    self.names.insert(format!("{to}{}", &p[from.len()..]), n);
                }
            }
        }
    }
}

/// Random work, a save, and a cut after every write of that save.
fn random_history(seed: u64, rounds: usize) {
    let dev = start();
    let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    let mut model = Model::default();
    let mut saved = model.tree();
    for round in 0..rounds {
        let image = dev.snapshot_storage();
        for _ in 0..1 + rng.next(8) {
            model.step(&mut rng);
        }
        assert_eq!(tree(), model.tree(), "seed {seed} round {round}: before saving");
        dev.clear_ordered_log();
        commit();
        let ops = dev.take_ordered_log();
        assert_store_accounting(HEAP_END, false);
        let end = dev.snapshot_storage();
        let target = model.tree();
        let mut img = image;
        let mut reached = false;
        for op in &ops {
            let OrderedOp::Write(lba, data) = op else { continue };
            let at = *lba as usize * BS;
            img[at..at + BS].copy_from_slice(data);
            dev.restore_storage(&img);
            simulate_reboot();
            let now = tree();
            assert!(now == target || now == saved, "seed {seed} round {round}: neither before nor after");
            // Once the new state is durable it never goes back.
            assert!(!reached || now == target, "seed {seed} round {round}: went back in time");
            reached = now == target && target != saved;
        }
        // Every other round goes on from a reboot instead of the running system.
        dev.restore_storage(&end);
        simulate_reboot();
        assert_eq!(tree(), target, "seed {seed} round {round}: after a reboot");
        check_blocks_after_boot();
        saved = target;
    }
    // Nothing is lost: what is on disk is what the tree needs, plus the epoch blobs.
    let files: BTreeSet<BlobId> = model.names.keys().map(|p| blob_of(p)).collect();
    let extra = mapped_blobs() - files.iter().filter(|b| object_store::lookup_mapping(b).unwrap().is_some()).count();
    assert!(extra <= 1 + 6, "seed {seed}: {extra} blobs on disk that nothing names");
    teardown();
}

#[test]
fn random_histories_survive_every_cut() {
    for seed in 1..=12 {
        random_history(seed, 10);
    }
}

#[test]
fn component_names_used_by_the_model_are_valid() {
    assert!(validate_component(b"n0").is_ok());
}

// ─────────────────────────────────────────────────────────────────────────────
// Files larger than the biggest allocation of the kernel (16 MiB)
// ─────────────────────────────────────────────────────────────────────────────

const LARGE: usize = 20 * 1024 * 1024 + 12_345;

/// A saved file of `LARGE` bytes, no longer in memory.
fn large_file_after_reboot(path: &str) -> Vec<u8> {
    teardown();
    setup_disk(BS as u32, 4 * BLOCKS_16_MIB);
    // SAFETY: only sets the "ready" flag; no other thread runs yet.
    unsafe { fs_bridge_init() };
    boot_recovery_sequence().expect("first boot");
    let data = bytes(5, LARGE);
    let fd = fs_open(path.as_bytes(), open_flags::O_RDWR | open_flags::O_CREAT, 0o644, PID)
        .expect("create") as u32;
    for part in data.chunks(1 << 20) {
        let n = fs_write(fd, part.as_ptr() as u64, part.len(), PID).expect("write");
        assert_eq!(n as usize, part.len());
    }
    fs_close(fd, PID).expect("close");
    commit();
    simulate_reboot();
    data
}

#[test]
fn a_large_file_can_be_read_after_a_reboot() {
    let data = large_file_after_reboot("/big");
    let fd = fs_open(b"/big", open_flags::O_RDONLY, 0, PID).expect("open") as u32;
    let mut got = vec![0u8; LARGE + 1];
    // In one call: the size of a read is the choice of the program.
    let n = fs_read(fd, got.as_mut_ptr() as u64, got.len(), PID).expect("read");
    assert_eq!(n as usize, LARGE);
    assert!(got[..LARGE] == data[..], "content changed");
    assert_eq!(fs_read(fd, got.as_mut_ptr() as u64, 1, PID).expect("end"), 0);
    fs_close(fd, PID).expect("close");
    teardown();
}

/// What a private `mmap` copies: before, a failure left zeros in the place of the file.
#[test]
fn a_large_range_is_copied_whole_or_refused() {
    let data = large_file_after_reboot("/big");
    let blob = blob_of("/big");
    let mut got = vec![0u8; LARGE];
    let n = copy_blob_to_user(&blob, 4096, got.as_mut_ptr() as u64, LARGE).expect("copy");
    assert_eq!(n, LARGE - 4096);
    assert!(got[..n] == data[4096..], "content changed");
    let missing = BlobId([0x5A; 32]);
    assert!(copy_blob_to_user(&missing, 0, got.as_mut_ptr() as u64, 10).is_err());
    teardown();
}

#[test]
fn a_large_file_can_be_changed_after_a_reboot() {
    let mut data = large_file_after_reboot("/big");
    let fd = fs_open(b"/big", open_flags::O_RDWR | open_flags::O_APPEND, 0, PID).expect("open") as u32;
    assert_eq!(fs_write(fd, b"end".as_ptr() as u64, 3, PID).expect("append"), 3);
    fs_close(fd, PID).expect("close");
    data.extend_from_slice(b"end");
    commit();
    simulate_reboot();
    let mut got = vec![0u8; data.len()];
    let n = copy_blob_to_user(&blob_of("/big"), 0, got.as_mut_ptr() as u64, got.len()).expect("copy");
    assert_eq!(n, data.len());
    assert!(got == data, "content changed");
    teardown();
}

/// Neither of these needs the content; both used to try to load it, again and again.
#[test]
fn a_large_file_is_not_a_directory() {
    large_file_after_reboot("/big");
    assert_eq!(fs_rmdir(b"/big", PID), Err(FsBridgeError::NotDir));
    assert_eq!(fs_mkdir(b"/big/sub", 0o755, PID), Err(FsBridgeError::NotDir));
    assert_eq!(fs_open(b"/big/sub", open_flags::O_RDONLY, 0, PID), Err(FsBridgeError::NotDir));
    teardown();
}

#[test]
fn native_calls_read_a_large_file() {
    let data = large_file_after_reboot("/big");
    let blob = blob_of("/big");
    let frozen = blob_load::freeze(&blob).expect("load").expect("exists");
    assert_eq!(frozen.len(), LARGE);
    assert_eq!(frozen.content_hash(), BlobId::from_bytes_blake3(&data));
    teardown();
}

/// Content, mode, owner and date of a file.
fn everything_about(path: &str) -> (Option<Vec<u8>>, Attributes) {
    (read(path), attributes::get(&blob_of(path)).expect("attributes"))
}

#[test]
fn rights_and_dates_survive_a_restart_and_match_the_content_at_every_cut() {
    let dev = start();
    let date = |day: i64| Some(LinuxTimespec { tv_sec: day * 86_400, tv_nsec: 5 });
    write_file("/secret", &bytes(1, 3 * BS));
    fs_chmod(b"/secret", 0o600, PID).expect("chmod");
    fs_chown(b"/secret", 1000, 100, PID).expect("chown");
    upsert_times(blob_of("/secret"), date(3), date(4));
    write_file("/other", b"untouched");
    commit();
    let before = everything_about("/secret");
    assert_eq!((before.1.mode, before.1.uid, before.1.gid), (0o100_600, 1000, 100));
    simulate_reboot();
    assert_eq!(everything_about("/secret"), before);
    let other = everything_about("/other");
    assert!(other.1.modified.seconds >= 0 && other.1.uid == 0);

    // New content and new rights, in the same save.
    let image = dev.snapshot_storage();
    write_file("/secret", &bytes(2, 2 * BS));
    fs_chmod(b"/secret", 0o644, PID).expect("chmod");
    upsert_times(blob_of("/secret"), date(5), date(6));
    let after = everything_about("/secret");
    dev.clear_ordered_log();
    commit();
    let (mut img, mut seen_after) = (image, false);
    for op in &dev.take_ordered_log() {
        let OrderedOp::Write(lba, data) = op else { continue };
        let at = *lba as usize * BS;
        img[at..at + BS].copy_from_slice(data);
        dev.restore_storage(&img);
        simulate_reboot();
        let now = everything_about("/secret");
        assert!(now == before || now == after, "content of one version, rights of the other");
        assert!(!seen_after || now == after);
        seen_after = now == after;
    }
    assert!(seen_after);
    teardown();
}

#[test]
fn a_damaged_list_of_rights_loses_no_file() {
    let dev = start();
    write_file("/kept", b"content");
    fs_chmod(b"/kept", 0o600, PID).expect("chmod");
    commit();
    let list = BlobId::from_bytes_blake3(b"exofs:attributes");
    let place = object_store::lookup_mapping(&list).expect("lookup").expect("saved").base_lba as usize * BS;
    let mut image = dev.snapshot_storage();
    image[place + 20] ^= 4;
    dev.restore_storage(&image);
    simulate_reboot();
    assert_eq!(read("/kept").as_deref(), Some(&b"content"[..]));
    // Still private: its rights are not known any more, and could not be more than that.
    let rights = attributes::get(&blob_of("/kept")).expect("rights");
    assert_eq!((rights.mode, rights.uid), (0o100_600, 0));
    // The next save writes a good list again.
    fs_chmod(b"/kept", 0o640, PID).expect("chmod");
    commit();
    simulate_reboot();
    assert_eq!(everything_about("/kept").1.mode, 0o100_640);
    // And a removed file leaves nothing in it.
    let blob = blob_of("/kept");
    fs_unlink(b"/kept", PID).expect("unlink");
    commit();
    simulate_reboot();
    assert!(attributes::get(&blob).is_none());
    teardown();
}
