//! Large files, rights and dates after a restart.

use alloc::vec;
use alloc::vec::Vec;

use super::super::support::OrderedOp;
use super::super::crash::{setup_disk, simulate_reboot, teardown};
use crate::fs::exofs::cache::blob_cache::BLOB_CACHE;
use crate::fs::exofs::core::BlobId;
use crate::fs::exofs::recovery::boot_recovery::boot_recovery_sequence;
use crate::fs::exofs::syscall::attributes::{self, Attributes};
use crate::fs::exofs::syscall::object_fd::open_flags;
use crate::syscall::fs_bridge::file_ops::copy_blob_to_user;
use crate::syscall::fs_bridge::{
    fs_bridge_init, fs_chmod, fs_chown, fs_close, fs_mkdir, fs_open, fs_pread64, fs_pwrite64, fs_read, fs_rmdir, fs_sync,
    fs_unlink, fs_write, upsert_times, FsBridgeError, LinuxTimespec,
};
use super::support::{BLOCKS_16_MIB, BS, PID, blob_of, bytes, commit, disk, read, start, write_file, write_unasked};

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
    let n = copy_blob_to_user(&blob, 4096, got.as_mut_ptr() as u64, LARGE, None).expect("copy");
    assert_eq!(n, LARGE - 4096);
    assert!(got[..n] == data[4096..], "content changed");
    let missing = BlobId([0x5A; 32]);
    assert!(copy_blob_to_user(&missing, 0, got.as_mut_ptr() as u64, 10, None).is_err());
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
    let n = copy_blob_to_user(&blob_of("/big"), 0, got.as_mut_ptr() as u64, got.len(), None).expect("copy");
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
fn a_large_file_is_read_whole_after_a_restart() {
    let data = large_file_after_reboot("/big");
    // Larger than one allocation: piece by piece, and every piece in its place.
    let fd = fs_open(b"/big", open_flags::O_RDONLY, 0, PID).expect("open") as u32;
    let mut piece = alloc::vec![0u8; 1024 * 1024 + 17];
    let mut at = 0;
    while at < LARGE {
        let got = fs_pread64(fd, piece.as_mut_ptr() as u64, piece.len(), at as u64, PID).expect("read") as usize;
        assert!(got != 0 && piece[..got] == data[at..at + got], "at {at}");
        at += got;
    }
    fs_close(fd, PID).expect("close");
    teardown();
}

/// The memory has room for a tenth of the file: it is read, changed and saved all the same.
#[test]
fn a_file_larger_than_the_memory_is_used_like_another_one() {
    let mut data = large_file_after_reboot("/big");
    BLOB_CACHE.limit_to_memory(4 * (LARGE as u64 / 10));
    let fd = fs_open(b"/big", open_flags::O_RDWR, 0, PID).expect("open") as u32;
    let mut piece = vec![0u8; 1 << 20];
    for turn in 0..2u8 {
        let mut at = 0;
        while at < LARGE {
            let got = fs_pread64(fd, piece.as_mut_ptr() as u64, piece.len(), at as u64, PID).unwrap_or_else(|error| panic!("{turn}, at {at}: {error:?}")) as usize;
            assert!(got != 0 && piece[..got] == data[at..at + got], "{turn}, at {at}");
            // Every piece is changed, and none of them is saved by hand.
            piece[..got].iter_mut().for_each(|byte| *byte ^= turn + 1);
            let wrote = fs_pwrite64(fd, piece.as_ptr() as u64, got, at as u64, PID);
            assert_eq!(wrote, Ok(got as i64), "{turn}, at {at}");
            data[at..at + got].copy_from_slice(&piece[..got]);
            at += got;
            assert!(BLOB_CACHE.used_bytes() <= BLOB_CACHE.max_bytes());
        }
    }
    fs_close(fd, PID).expect("close");
    commit();
    simulate_reboot();
    let fd = fs_open(b"/big", open_flags::O_RDONLY, 0, PID).expect("open") as u32;
    for (i, part) in data.chunks(piece.len()).enumerate() {
        assert_eq!(fs_pread64(fd, piece.as_mut_ptr() as u64, piece.len(), (i << 20) as u64, PID), Ok(part.len() as i64));
        assert!(piece[..part.len()] == *part, "{i}");
    }
    teardown();
}

/// `cat a a a > b`, faster than anything is saved by itself: what is read needs room that what was written has taken.
#[test]
fn a_copy_larger_than_the_memory_reads_and_writes_in_turn() {
    const PART: usize = 1 << 20;
    let data = large_file_after_reboot("/a");
    let was = BLOB_CACHE.max_bytes();
    BLOB_CACHE.limit_to_memory(4 * 6 * PART as u64);
    let from = fs_open(b"/a", open_flags::O_RDONLY, 0, PID).expect("open") as u32;
    let to = fs_open(b"/b", open_flags::O_RDWR | open_flags::O_CREAT, 0o644, PID).expect("create") as u32;
    let mut part = vec![0u8; PART];
    for at in (0..LARGE).step_by(PART) {
        let n = fs_read(from, part.as_mut_ptr() as u64, PART, PID).expect("read") as usize;
        assert!(part[..n] == data[at..at + n]);
        assert_eq!(fs_write(to, part.as_ptr() as u64, n, PID), Ok(n as i64), "at {at}");
    }
    // The pages that programs share are changed without asking anybody.
    commit();
    write_unasked("/c", &bytes(9, 6 * PART - 8 * BS));
    assert!(BLOB_CACHE.unsaved().blocks as usize * BS > 5 * PART);
    for at in (0..LARGE).step_by(PART) {
        let n = fs_pread64(from, part.as_mut_ptr() as u64, PART, at as u64, PID).expect("read again") as usize;
        assert!(part[..n] == data[at..at + n]);
    }
    fs_close(from, PID).expect("close");
    fs_close(to, PID).expect("close");
    commit();
    simulate_reboot();
    BLOB_CACHE.limit_to_memory(4 * was);
    let copy = fs_open(b"/b", open_flags::O_RDONLY, 0, PID).expect("open") as u32;
    let mut got = vec![0u8; LARGE + 1];
    assert_eq!(fs_read(copy, got.as_mut_ptr() as u64, got.len(), PID), Ok(LARGE as i64));
    assert!(got[..LARGE] == data[..], "content changed");
    fs_close(copy, PID).expect("close");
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

/// A removed file leaves nothing of its rights: whoever gets its number later has nothing to do with it.
#[test]
fn a_removed_file_leaves_no_rights() {
    start();
    write_file("/kept", b"content");
    fs_chmod(b"/kept", 0o600, PID).expect("chmod");
    commit();
    simulate_reboot();
    assert_eq!(everything_about("/kept").1.mode, 0o100_600);
    // A change of rights alone is saved too.
    fs_chmod(b"/kept", 0o640, PID).expect("chmod");
    assert_eq!(fs_sync(PID), Ok(0));
    simulate_reboot();
    assert_eq!(everything_about("/kept").1.mode, 0o100_640);
    let blob = blob_of("/kept");
    fs_unlink(b"/kept", PID).expect("unlink");
    commit();
    assert!(!disk().has_rights(&blob));
    simulate_reboot();
    assert!(attributes::get(&blob).is_none());
    teardown();
}
