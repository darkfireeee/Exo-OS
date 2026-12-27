//! The power goes at every block.

use alloc::format;

use super::super::support::OrderedOp;
use super::super::test_catalog_v2_crash::{run_crash_matrix, simulate_reboot, teardown};
use crate::fs::exofs::cache::blob_cache::BLOB_CACHE;
use crate::fs::exofs::syscall::epoch_commit::{commit_current_epoch, current_epoch};
use crate::fs::exofs::syscall::object_fd::open_flags;
use crate::syscall::fs_bridge::{fs_fsync, fs_open, fs_unlink, fs_write};
use super::support::{
    BS, PID, bytes, check_blocks_after_boot, check_every_cut, commit, mkdir, names, read, rename,
    start, tree, write_file,
};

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
