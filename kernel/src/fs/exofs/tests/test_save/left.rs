//! The kernel is replaced while the disk does not have everything yet: the next one has what the former one had.

use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use super::super::crash::{reset_ram_state, simulate_reboot, teardown};
use crate::exophoenix::heritage::tests::{flip, leave_files, next_kernel_starts, pages_of};
use crate::exophoenix::spare;
use crate::fs::exofs::syscall::attributes;
use crate::syscall::fs_bridge::{fs_chmod, fs_close, fs_ftruncate, fs_pwrite64, fs_rmdir, fs_unlink};
use super::support::{blob_of, bytes, check_blocks_after_boot, commit, mkdir, open_rw, rename, start, tree, write_file, BS, PID};

type Tree = BTreeMap<String, Option<Vec<u8>>>;

fn change(path: &str, offset: usize, data: &[u8]) {
    let fd = open_rw(path);
    fs_pwrite64(fd, data.as_ptr() as u64, data.len(), offset as u64, PID).expect("write");
    fs_close(fd, PID).expect("close");
}

fn cut(path: &str, len: usize) {
    let fd = open_rw(path);
    fs_ftruncate(fd, len as u64, PID).expect("size");
    fs_close(fd, PID).expect("close");
}

/// What the disk has, and what programs have done since. Every kind of change.
fn work() -> (Tree, Tree) {
    mkdir("/d");
    write_file("/kept", &bytes(1, 5 * BS));
    write_file("/longer", &bytes(2, 2 * BS + 7));
    write_file("/shorter", &bytes(3, 4 * BS));
    write_file("/d/gone", &bytes(4, BS));
    write_file("/d/moved", &bytes(5, 3 * BS));
    commit();
    let old = tree();
    change("/kept", BS + 100, &bytes(6, BS));
    change("/longer", 6 * BS + 1, b"far");
    cut("/shorter", 10);
    cut("/shorter", 3 * BS);
    fs_unlink(b"/d/gone", PID).expect("unlink");
    mkdir("/e");
    rename("/d/moved", "/e/moved");
    write_file("/e/new", &bytes(7, 9 * BS + 1));
    fs_chmod(b"/kept", 0o600, PID).expect("chmod");
    let new = tree();
    assert_ne!(old, new);
    (old, new)
}

#[test]
fn what_the_disk_did_not_have_is_there() {
    start();
    let (old, new) = work();
    let letter = leave_files().expect("a letter");
    assert!(next_kernel_starts());
    simulate_reboot();
    assert_eq!(spare::left(), 0, "it is read once");
    assert_eq!(tree(), new);
    assert_eq!(attributes::get(&blob_of("/kept")).expect("rights").mode & 0o777, 0o600);
    check_blocks_after_boot();
    // And the disk has it.
    simulate_reboot();
    assert_eq!(tree(), new);
    // Without a letter, it is as after a power cut.
    let _ = letter;
    write_file("/late", b"late");
    simulate_reboot();
    assert_eq!(tree(), new);
    assert_ne!(old, new);
    teardown();
}

#[test]
fn nothing_is_left_when_the_disk_has_all_of_it() {
    start();
    work();
    commit();
    assert_eq!(leave_files(), None);
    teardown();
}

/// A bit that has changed anywhere: all is as the disk had it. Never a part of what was left.
#[test]
fn damage_is_never_saved() {
    start();
    work();
    let letter = leave_files().expect("a letter");
    let (own, named) = pages_of(letter);
    for &page in &own {
        for bit in (0..512 * 64).step_by(509) {
            flip(page, bit);
            spare::leave(letter);
            assert!(!next_kernel_starts(), "{bit}");
            assert_eq!(spare::left(), 0);
            flip(page, bit);
        }
    }
    teardown();
    // In a page of a file, this is only known once it is read.
    for number in 0..named.len() {
        start();
        let (old, _) = work();
        let letter = leave_files().expect("a letter");
        flip(pages_of(letter).1[number], 40 * number + 3);
        assert!(next_kernel_starts());
        simulate_reboot();
        assert_eq!(tree(), old, "{number}");
        check_blocks_after_boot();
        teardown();
    }
}

#[test]
fn what_was_left_is_only_for_the_disk_that_it_is_about() {
    start();
    work();
    let letter = leave_files().expect("a letter");
    spare::leave(0);
    // Somebody else goes on with this disk.
    for turn in 0..4 {
        write_file("/other", &bytes(turn, BS));
        commit();
    }
    let now = tree();
    spare::leave(letter);
    assert!(next_kernel_starts());
    simulate_reboot();
    assert_eq!(tree(), now);
    teardown();
}

/// The save that was under way when the kernel stopped may have come to the disk, or not.
#[test]
fn a_save_that_was_under_way_changes_nothing() {
    start();
    let (_, new) = work();
    leave_files().expect("a letter");
    let letter = spare::left();
    spare::leave(0);
    commit();
    spare::leave(letter);
    assert!(next_kernel_starts());
    simulate_reboot();
    assert_eq!(tree(), new);
    check_blocks_after_boot();
    teardown();
}

/// The power goes at each write of the next kernel: the disk has all of it, or what it had.
#[test]
fn the_power_goes_while_it_is_saved() {
    let mut seen = [false; 2];
    for writes in 0..200 {
        let dev = start();
        let (old, new) = work();
        leave_files().expect("a letter");
        assert!(next_kernel_starts());
        reset_ram_state();
        dev.set_crash_after(writes);
        let _ = crate::fs::exofs::recovery::boot_recovery::boot_recovery_sequence();
        dev.clear_crash();
        spare::leave(0);
        simulate_reboot();
        let now = tree();
        let is_new = now == new;
        assert!(is_new || now == old, "{writes}");
        seen[usize::from(is_new)] = true;
        check_blocks_after_boot();
        teardown();
        if seen == [true; 2] && writes > 20 {
            return;
        }
    }
    panic!("{seen:?}");
}

/// Programs work, saves come at any time, and the kernel is replaced again and again.
#[test]
fn histories_with_many_kernels() {
    for seed in 1..=200u64 {
        let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15);
        let mut below = |limit: u64| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 9) % limit
        };
        start();
        mkdir("/d");
        for step in 0..60 {
            let path = |number: u64| format!("{}/f{}", if number & 1 == 0 { "" } else { "/d" }, number / 2);
            let (one, other) = (path(below(10)), path(below(10)));
            let is_there = tree().contains_key(&one);
            match below(10) {
                0..=2 => write_file(&one, &bytes(step, below(5 * BS as u64) as usize)),
                3 | 4 if is_there => change(&one, below(6 * BS as u64) as usize, &bytes(step, 1 + below(2 * BS as u64) as usize)),
                5 if is_there => cut(&one, below(5 * BS as u64) as usize),
                6 if is_there => _ = fs_unlink(one.as_bytes(), PID).expect("unlink"),
                7 if is_there && one != other => rename(&one, &other),
                8 => commit(),
                9 => {
                    let before = tree();
                    let has_left = leave_files().is_some();
                    assert_eq!(next_kernel_starts(), has_left);
                    simulate_reboot();
                    assert_eq!(tree(), before, "seed {seed}, step {step}");
                    check_blocks_after_boot();
                }
                _ => {}
            }
        }
        let _ = fs_rmdir(b"/none", PID);
        teardown();
    }
}
