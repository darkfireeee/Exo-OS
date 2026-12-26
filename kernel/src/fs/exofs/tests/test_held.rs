//! test_held.rs — An attack on files, then a power cut at each block of the save: what a person gets back.
//! See `security/activity/on_disk.rs`.

extern crate alloc;

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use super::support::{MockBlockDevice, OrderedOp};
use super::test_catalog_v2_crash::{assert_store_accounting, run_crash_matrix, setup_disk, simulate_reboot, teardown};
use crate::fs::exofs::recovery::boot_recovery::boot_recovery_sequence;
use crate::fs::exofs::recovery::check::Check;
use crate::fs::exofs::syscall::epoch_commit::commit_current_epoch;
use crate::fs::exofs::syscall::object_fd::open_flags;
use crate::process::core::{pcb::{Credentials, ProcessControlBlock}, pid::Pid, registry::PROCESS_REGISTRY};
use crate::security::activity::{self, before::Given, on_disk};
use crate::syscall::fs_bridge::file_ops::read_with_memory;
use crate::syscall::fs_bridge::path_ops::resolution::path_entry;
use crate::syscall::fs_bridge::{fs_bridge_init, fs_close, fs_mkdir, fs_open, fs_rename, fs_rmdir, fs_symlink, fs_unlink, fs_write};
use alloc::sync::Arc;

const BS: usize = 4096;
const HEAP_END: u64 = 4094;
/// Nobody watches this one.
const PERSON: u32 = 7;
const BAD: u32 = 3107;
const FILES: usize = 5;

fn start() -> Arc<MockBlockDevice> {
    let dev = setup_disk(BS as u32, 4096);
    // SAFETY: only sets the "ready" flag; no other thread runs yet.
    unsafe { fs_bridge_init() };
    boot_recovery_sequence().expect("first boot");
    fs_mkdir(b"/home", 0o755, PERSON).expect("mkdir");
    for i in 0..FILES {
        write(PERSON, &path(i), &letter(i));
    }
    commit();
    dev
}

/// `BAD` runs a command of a person.
fn with_an_attack<T>(act: impl FnOnce() -> T) -> T {
    // SAFETY: the tests that change the registry hold the same lock as the others of ExoFS.
    unsafe { PROCESS_REGISTRY.init(4096) };
    let _was_there = PROCESS_REGISTRY.remove(Pid(BAD)).is_ok();
    let thread = crate::scheduler::core::task::ThreadId(BAD.into());
    PROCESS_REGISTRY.insert(ProcessControlBlock::new(Pid(BAD), Pid::INIT, Pid(BAD), thread, Credentials::ROOT, 32, 0, 0)).unwrap();
    activity::begin(PROCESS_REGISTRY.find_by_pid(Pid(BAD)).unwrap());
    let result = act();
    PROCESS_REGISTRY.remove(Pid(BAD)).unwrap();
    result
}

fn path(i: usize) -> String {
    format!("/home/letter {i}")
}

fn letter(i: usize) -> Vec<u8> {
    format!("Dear {i}, we have walked all day, and here is what we have seen on the way. ").repeat(40 + 30 * i).into_bytes()
}

fn noise(i: usize) -> Vec<u8> {
    (0..letter(i).len() as u64 / 32 + 1).flat_map(|n| *blake3::hash(&(n + 1000 * i as u64).to_le_bytes()).as_bytes()).collect()
}

fn write(pid: u32, path: &str, content: &[u8]) {
    let fd = fs_open(path.as_bytes(), open_flags::O_CREAT | open_flags::O_RDWR | open_flags::O_TRUNC, 0o600, pid).expect("open");
    assert_eq!(fs_write(fd as u32, content.as_ptr() as u64, content.len(), pid), Ok(content.len() as i64));
    fs_close(fd as u32, pid).expect("close");
}

fn read(path: &str) -> Option<Vec<u8>> {
    let (blob, _) = path_entry(path.as_bytes()).ok()?;
    read_with_memory(&blob, 0, usize::MAX >> 1).ok()
}

fn commit() {
    commit_current_epoch().expect("commit");
}

/// The three ways: in its place, another file in its place, and removed.
fn spoil(i: usize) {
    match i % 3 {
        0 => write(BAD, &path(i), &noise(i)),
        1 => {
            write(BAD, "/home/new", &noise(i));
            fs_rename(b"/home/new", path(i).as_bytes(), BAD).expect("rename");
        }
        _ => {
            write(BAD, &format!("{}.locked", path(i)), &noise(i));
            // It has to read it first.
            let fd = fs_open(path(i).as_bytes(), open_flags::O_RDONLY, 0, BAD).expect("open");
            fs_close(fd as u32, BAD).expect("close");
            fs_unlink(path(i).as_bytes(), BAD).expect("unlink");
        }
    }
}

fn are_good() -> bool {
    (0..FILES).all(|i| read(&path(i)) == Some(letter(i)))
}

/// What the check of the disk says, and whether there is as much room as there should be.
fn disk_is_good() {
    let mut out = Vec::new();
    let mut check = Check::start(false, &mut out).expect("check");
    while !check.step(&mut out).expect("check") {}
    assert_eq!(check.totals().problems(), 0, "{}", String::from_utf8_lossy(&out));
    assert_store_accounting(HEAP_END, false);
}

/// After a restart: the files are good, or a person can have them back. `true`: they had to.
fn all_comes_back(when: &str) -> bool {
    let were_lost = !are_good();
    if were_lost {
        let (number, _) = on_disk::waiting(0).unwrap_or_else(|| panic!("{when}: files are lost, and nobody knows: {:?}", (0..FILES).map(|i| read(&path(i)).map(|now| now == letter(i))).collect::<Vec<_>>()));
        let given = activity::end(number).expect("it waits");
        assert!(are_good() && given.not == 0 && given.back != 0, "{when}: {given:?}");
    }
    assert!(on_disk::waiting(0).is_none(), "{when}");
    // The answer is kept too, and the copies leave the disk.
    commit();
    disk_is_good();
    simulate_reboot();
    assert!(are_good() && on_disk::waiting(0).is_none(), "{when}: asked again");
    were_lost
}

#[test]
fn a_power_cut_at_any_moment_leaves_the_files_or_their_copies() {
    let dev = start();
    let mut image = dev.snapshot_storage();
    dev.clear_ordered_log();
    with_an_attack(|| {
        // One save in the middle of the attack, one after it was held.
        (0..3).for_each(spoil);
        commit();
        (3..FILES).for_each(spoil);
        assert!(activity::pause(BAD, 12));
        commit();
    });
    let mut given = Vec::new();
    for op in &dev.take_ordered_log() {
        let OrderedOp::Write(lba, data) = op else { continue };
        let at = *lba as usize * BS;
        image[at..at + BS].copy_from_slice(data);
        dev.restore_storage(&image);
        simulate_reboot();
        given.push(all_comes_back(&format!("write {}", given.len())));
    }
    assert!(!given[0] && *given.last().unwrap(), "{given:?}");
    on_disk::forget_all();
    teardown();
}

/// The writes between two flushes may reach the disk in any order, and be cut in the middle.
#[test]
fn nothing_is_lost_whatever_the_disk_does_first() {
    for way in 0..3 {
        let dev = start();
        let image = dev.snapshot_storage();
        dev.clear_ordered_log();
        with_an_attack(|| {
            spoil(way);
            assert!(activity::pause(BAD, 12));
            commit();
        });
        let ops = dev.take_ordered_log();
        let mut given = [0, 0];
        run_crash_matrix(&dev, &image, &ops, BS, |model| given[usize::from(all_comes_back(&format!("way {way}, {model}, {given:?}")))] += 1);
        assert!(given[0] > 0 && given[1] > 0, "{given:?}");
        on_disk::forget_all();
        teardown();
    }
}

#[test]
fn what_a_person_lets_go_on_is_not_asked_again() {
    let _dev = start();
    with_an_attack(|| {
        (0..FILES).for_each(spoil);
        assert!(activity::pause(BAD, 13));
        commit();
    });
    simulate_reboot();
    let (number, why) = on_disk::waiting(0).expect("it waits");
    assert_eq!((why, on_disk::waiting(1)), (13, None));
    // It waits as long as nobody answers.
    commit();
    disk_is_good();
    simulate_reboot();
    assert_eq!(on_disk::waiting(0), Some((number, 13)));
    assert!(activity::allow(number));
    commit();
    disk_is_good();
    simulate_reboot();
    assert!(on_disk::waiting(0).is_none() && read(&path(0)) == Some(noise(0)));
    on_disk::forget_all();
    teardown();
}

#[test]
fn work_that_has_ended_leaves_no_copy() {
    let dev = start();
    with_an_attack(|| {
        // Two files that a person protects, and a save meanwhile.
        spoil(0);
        spoil(3);
        commit();
    });
    let image = dev.snapshot_storage();
    // The power is cut now: that is no attack.
    simulate_reboot();
    assert!(on_disk::waiting(0).is_none());
    commit();
    disk_is_good();
    // It ends as usual: the next save forgets the copies.
    dev.restore_storage(&image);
    simulate_reboot();
    commit();
    disk_is_good();
    on_disk::forget_all();
    teardown();
}

#[test]
fn a_file_that_a_person_has_made_since_is_not_replaced() {
    let _dev = start();
    with_an_attack(|| {
        (0..FILES).for_each(spoil);
        assert!(activity::pause(BAD, 12));
        commit();
    });
    simulate_reboot();
    // The attack has removed this one, has put another one in the place of that one, and has spoiled the last one.
    write(PERSON, &path(2), b"written again");
    fs_unlink(path(1).as_bytes(), PERSON).expect("unlink");
    write(PERSON, &path(1), b"written again too");
    write(PERSON, &path(0), b"from my own copy");
    // Even after another start.
    commit();
    simulate_reboot();
    let (number, _) = on_disk::waiting(0).expect("it waits");
    assert_eq!(activity::end(number), Some(Given { back: FILES as u32, not: 0 }));
    assert_eq!([2, 1, 0].map(|i| read(&path(i)).unwrap()), [&b"written again"[..], b"written again too", b"from my own copy"]);
    assert!((0..3).all(|i| read(&format!("{}.before", path(i))) == Some(letter(i))));
    assert!((3..FILES).all(|i| read(&path(i)) == Some(letter(i))));
    on_disk::forget_all();
    teardown();
}

/// The machine saves by itself every few seconds, and the power may go right after.
#[test]
fn a_save_while_the_files_come_back_forgets_none_of_them() {
    use crate::security::activity::before::tests::AFTER_EACH_FILE;
    use core::sync::atomic::{AtomicUsize, Ordering};
    static STOP_AFTER: AtomicUsize = AtomicUsize::new(0);
    static SAVED: spin::Mutex<Option<Vec<u8>>> = spin::Mutex::new(None);
    static DISK: spin::Mutex<Option<Arc<MockBlockDevice>>> = spin::Mutex::new(None);
    for files in 1..FILES {
        let dev = start();
        with_an_attack(|| {
            (0..FILES).for_each(spoil);
            assert!(activity::pause(BAD, 12));
            commit();
        });
        simulate_reboot();
        STOP_AFTER.store(files, Ordering::Relaxed);
        *DISK.lock() = Some(Arc::clone(&dev));
        *AFTER_EACH_FILE.lock() = Some(|| {
            if STOP_AFTER.fetch_sub(1, Ordering::Relaxed) == 1 {
                commit();
                *SAVED.lock() = DISK.lock().as_ref().map(|disk| disk.snapshot_storage());
            }
        });
        let (number, _) = on_disk::waiting(0).expect("it waits");
        assert!(activity::end(number).is_some() && are_good());
        *AFTER_EACH_FILE.lock() = None;
        // The power had gone just after that save.
        dev.restore_storage(&SAVED.lock().take().expect("a save"));
        simulate_reboot();
        assert!(all_comes_back(&format!("after {files} files")));
        on_disk::forget_all();
        teardown();
    }
}

/// The attack removes the folders too, or puts a link to somewhere else in their place.
#[test]
fn removed_folders_come_back_with_their_files() {
    let _dev = start();
    fs_mkdir(b"/home/a", 0o755, PERSON).expect("mkdir");
    fs_mkdir(b"/home/a/b", 0o755, PERSON).expect("mkdir");
    fs_mkdir(b"/elsewhere", 0o755, PERSON).expect("mkdir");
    write(PERSON, "/home/a/b/one", &letter(1));
    let attack = || {
        with_an_attack(|| {
            write(BAD, "/home/a/b/one", &noise(1));
            fs_unlink(b"/home/a/b/one", BAD).expect("unlink");
            fs_rmdir(b"/home/a/b", BAD).expect("rmdir");
            fs_rmdir(b"/home/a", BAD).expect("rmdir");
            assert!(activity::pause(BAD, 12));
        });
    };
    attack();
    assert_eq!(activity::end(BAD), Some(Given { back: 1, not: 0 }));
    assert_eq!(read("/home/a/b/one"), Some(letter(1)));
    attack();
    fs_symlink(b"/elsewhere", b"/home/a", BAD).expect("symlink");
    assert_eq!(activity::end(BAD), Some(Given { back: 0, not: 1 }));
    assert!(read("/elsewhere/b/one").is_none());
    fs_unlink(b"/home/a", PERSON).expect("unlink");
    assert_eq!(activity::end(BAD), Some(Given { back: 1, not: 0 }));
    assert_eq!(read("/home/a/b/one"), Some(letter(1)));
    on_disk::forget_all();
    teardown();
}

#[test]
fn a_file_that_cannot_come_back_is_not_forgotten() {
    let _dev = start();
    fs_mkdir(b"/home/folder", 0o755, PERSON).expect("mkdir");
    write(PERSON, "/home/folder/one", &letter(1));
    commit();
    with_an_attack(|| {
        (0..3).for_each(spoil);
        write(BAD, "/home/folder/one", &noise(1));
        fs_unlink(b"/home/folder/one", BAD).expect("unlink");
        assert!(activity::pause(BAD, 12));
    });
    // Its folder is a file now, and a folder has the place of another file.
    fs_rmdir(b"/home/folder", PERSON).expect("rmdir");
    write(PERSON, "/home/folder", b"a file");
    fs_unlink(path(0).as_bytes(), PERSON).expect("unlink");
    fs_mkdir(path(0).as_bytes(), 0o755, PERSON).expect("mkdir");
    assert_eq!(activity::end(BAD), Some(Given { back: 3, not: 1 }));
    assert_eq!(read(&format!("{}.before", path(0))), Some(letter(0)));
    // Even after a restart, it is still there for the person, who makes room for it.
    commit();
    simulate_reboot();
    let (number, _) = on_disk::waiting(0).expect("it waits");
    assert_eq!(activity::end(number), Some(Given { back: 0, not: 1 }));
    fs_unlink(b"/home/folder", PERSON).expect("unlink");
    assert_eq!(activity::end(number), Some(Given { back: 1, not: 0 }));
    assert!(read("/home/folder/one") == Some(letter(1)) && on_disk::waiting(0).is_none() && activity::end(number).is_none());
    commit();
    disk_is_good();
    on_disk::forget_all();
    teardown();
}

#[test]
fn a_damaged_copy_loses_that_file_and_no_other() {
    let dev = start();
    with_an_attack(|| {
        (0..FILES).for_each(spoil);
        assert!(activity::pause(BAD, 12));
        commit();
    });
    let good = dev.snapshot_storage();
    // Each block that begins as a copy or as the list does.
    let mut damaged = 0;
    for at in (0..good.len()).step_by(BS) {
        if ![&b"EXOCOPY1"[..], b"EXOHELD1"].iter().any(|mark| good[at..at + BS].windows(8).any(|bytes| bytes == *mark)) {
            continue;
        }
        damaged += 1;
        let mut image = good.clone();
        image[at + 100] ^= 0x40;
        dev.restore_storage(&image);
        simulate_reboot();
        if let Some((number, _)) = on_disk::waiting(0) {
            let given = activity::end(number).expect("it waits");
            assert!(given.not == 0 && given.back as usize >= FILES - 1, "{given:?}");
        }
        assert!((0..FILES).filter(|&i| read(&path(i)).is_some_and(|now| now != letter(i) && now != noise(i))).count() == 0);
        commit();
    }
    assert!(damaged > FILES, "{damaged}");
    on_disk::forget_all();
    teardown();
}
