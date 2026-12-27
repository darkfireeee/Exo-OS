//! What happens while a save is being written.

use alloc::collections::BTreeSet;
use alloc::string::ToString;
use core::sync::atomic::Ordering;

use super::super::test_catalog_v2_crash::{simulate_reboot, teardown};
use crate::fs::exofs::cache::blob_cache::BLOB_CACHE;
use crate::fs::exofs::syscall::object_fd::open_flags;
use crate::syscall::fs_bridge::{fs_fsync, fs_link, fs_open, fs_sync, fs_unlink, fs_write};
use super::support::{
    BS, PID, blob_of, bytes, call_during_a_save, commit, during_next_save, mkdir, names, read,
    start, write_file,
};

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
