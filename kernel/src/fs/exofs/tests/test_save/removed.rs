//! Removed files: when their blocks come back.

use alloc::collections::BTreeSet;
use alloc::format;
use alloc::string::ToString;
use alloc::vec;
use alloc::vec::Vec;

use super::super::support::MockBlockDevice;
use super::super::test_catalog_v2_crash::{assert_store_accounting, simulate_reboot, teardown};
use crate::fs::exofs::cache::blob_cache::BLOB_CACHE;
use crate::fs::exofs::core::BlobId;
use crate::fs::exofs::syscall::epoch_commit::{commit_current_epoch, current_epoch};
use crate::fs::exofs::syscall::object_fd::open_flags;
use crate::fs::exofs::syscall::object_store;
use crate::syscall::fs_bridge::{
    fs_close, fs_link, fs_open, fs_pipe2, fs_read, fs_rmdir, fs_unlink, fs_write,
};
use super::support::{
    BS, DATA_START, HEAP_END, PID, blob_content, blob_of, bytes, commit, first_block_of,
    forget_saved_content, free_blocks, mapped_blobs, mkdir, names, open_rw, read, rename, start,
    write_file, write_program,
};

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
    use super::super::support::{close_fd, open_path};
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
    use super::super::support::FailMode;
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
    dev.inject_failure(list, 1, super::super::support::FailMode::FailRead);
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
