//! Files that programs have in their memory.

use alloc::boxed::Box;
use alloc::vec::Vec;

use super::super::test_catalog_v2_crash::{simulate_reboot, teardown};
use crate::fs::exofs::syscall::object_store;
use crate::syscall::fs_bridge::{fs_close, fs_ftruncate, fs_read, fs_sync, fs_unlink};
use super::support::{
    BS, PID, blob_of, bytes, commit, first_block_of, forget_saved_content, open_rw, read, start,
    write_file,
};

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
// FS-14: files changed through a shared mapping
// ─────────────────────────────────────────────────────────────────────────────

/// A page of a file as a program sees it after `mmap(MAP_SHARED)`.
#[repr(align(4096))]
pub(super) struct Page(pub(super) [u8; 4096]);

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
    dev.inject_failure(bad, 1, super::super::support::FailMode::FailRead);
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
