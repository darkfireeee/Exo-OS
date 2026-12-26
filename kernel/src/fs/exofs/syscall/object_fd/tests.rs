//! # fs/exofs/syscall/object_fd/tests.rs — Descriptor table unit tests

use crate::fs::exofs::syscall::object_fd::entry::FD_RESERVED;
use crate::fs::exofs::syscall::object_fd::table::ObjectFdTable;
use super::*;
use crate::fs::exofs::core::types::BlobId;

fn ok<T, E: core::fmt::Debug>(res: Result<T, E>) -> T {
    match res {
        Ok(value) => value,
        Err(err) => panic!("unexpected error: {err:?}"),
    }
}

fn make_blob(b: u8) -> BlobId {
    BlobId([b; 32])
}

fn fresh_table() -> &'static ObjectFdTable {
    static TABLE: ObjectFdTable = ObjectFdTable::new_const();
    TABLE.reset_all();
    &TABLE
}

#[test]
fn test_open_close_basic() {
    let t = fresh_table();
    let fd = ok(t.open(make_blob(1), open_flags::O_RDWR, 0, 0, 0));
    assert!(fd >= FD_RESERVED);
    assert!(t.close(fd));
}

#[test]
fn test_open_not_found_after_close() {
    let t = fresh_table();
    let fd = ok(t.open(make_blob(2), open_flags::O_RDONLY, 0, 0, 0));
    t.close(fd);
    assert!(t.get(fd).is_err());
}

#[test]
fn test_blob_id_of() {
    let t = fresh_table();
    let blob = make_blob(3);
    let fd = ok(t.open(blob, open_flags::O_RDONLY, 0, 0, 0));
    assert_eq!(ok(t.blob_id_of(fd)).0, blob.0);
    t.close(fd);
}

#[test]
fn test_open_count() {
    let t = fresh_table();
    assert_eq!(t.open_count(), 0);
    let fd1 = ok(t.open(make_blob(4), open_flags::O_RDWR, 0, 0, 0));
    let fd2 = ok(t.open(make_blob(5), open_flags::O_RDWR, 0, 0, 0));
    assert_eq!(t.open_count(), 2);
    t.close(fd1);
    assert_eq!(t.open_count(), 1);
    t.close(fd2);
    assert_eq!(t.open_count(), 0);
}

#[test]
fn test_set_cursor() {
    let t = fresh_table();
    let fd = ok(t.open(make_blob(6), open_flags::O_RDWR, 1024, 1, 0));
    ok(t.set_cursor(fd, 512));
    assert_eq!(ok(t.get(fd)).cursor, 512);
    t.close(fd);
}

#[test]
fn test_advance_cursor() {
    let t = fresh_table();
    let fd = ok(t.open(make_blob(7), open_flags::O_RDWR, 4096, 1, 0));
    ok(t.advance_cursor(fd, 100));
    assert_eq!(ok(t.get(fd)).cursor, 100);
    ok(t.advance_cursor(fd, 200));
    assert_eq!(ok(t.get(fd)).cursor, 300);
    t.close(fd);
}

#[test]
fn test_check_readable_rdonly() {
    let t = fresh_table();
    let fd = ok(t.open(make_blob(8), open_flags::O_RDONLY, 0, 0, 0));
    assert!(t.check_readable(fd).is_ok());
    assert!(t.check_writable(fd).is_err());
    t.close(fd);
}

#[test]
fn test_check_writable_wronly() {
    let t = fresh_table();
    let fd = ok(t.open(make_blob(9), open_flags::O_WRONLY, 0, 0, 0));
    assert!(t.check_writable(fd).is_ok());
    assert!(t.check_readable(fd).is_err());
    t.close(fd);
}

#[test]
fn test_invalid_flags_rejected() {
    let t = fresh_table();
    let r = t.open(make_blob(10), 0xDEAD_BEEF, 0, 0, 0);
    assert!(r.is_err());
}

#[test]
fn test_close_nonexistent_returns_false() {
    let t = fresh_table();
    assert!(!t.close(9999));
}

#[test]
fn test_get_invalid_fd_returns_err() {
    let t = fresh_table();
    assert!(t.get(0).is_err());
    assert!(t.get(3).is_err());
}

#[test]
fn test_dup_creates_distinct_fd_with_shared_cursor() {
    let t = fresh_table();
    let fd = ok(t.open(make_blob(11), open_flags::O_RDWR, 0, 0, 0));
    let dup_fd = ok(t.dup(fd));
    assert_ne!(fd, dup_fd);
    ok(t.set_cursor(fd, 123));
    assert_eq!(ok(t.get(dup_fd)).cursor, 123);

    t.close(fd);
    assert_eq!(ok(t.get(dup_fd)).cursor, 123);
    t.close(dup_fd);
    assert!(t.get(dup_fd).is_err(), "duplicate closed after final close");
}

#[test]
fn test_dup2_retargets_requested_fd() {
    let t = fresh_table();
    let fd = ok(t.open(make_blob(15), open_flags::O_RDWR, 0, 0, 0));
    let target_fd = fd.saturating_add(7);
    let dup_fd = ok(t.dup2(fd, target_fd));
    assert_eq!(dup_fd, target_fd);
    ok(t.set_cursor(fd, 64));
    assert_eq!(ok(t.get(target_fd)).cursor, 64);
    t.close(fd);
    assert_eq!(ok(t.get(target_fd)).cursor, 64);
    t.close(target_fd);
}

#[test]
fn test_set_status_flags_updates_shared_description() {
    let t = fresh_table();
    let fd = ok(t.open(make_blob(16), open_flags::O_RDWR, 0, 0, 0));
    let dup_fd = ok(t.dup(fd));
    let updated = ok(t.set_status_flags(dup_fd, open_flags::O_APPEND));
    assert_ne!(updated & open_flags::O_APPEND, 0);
    assert_ne!(ok(t.get(fd)).flags & open_flags::O_APPEND, 0);
    t.close(fd);
    t.close(dup_fd);
}

#[test]
fn test_dup_promotion_stress() {
    let t = fresh_table();

    let mut seed = 0u32;
    while seed < 128 {
        let fd = t.open(make_blob(seed as u8), open_flags::O_RDWR, 0, 0, 0);
        let fd = ok(fd);
        let mut fds = [0u32; 8];
        fds[0] = fd;

        let mut i = 1usize;
        while i < fds.len() {
            fds[i] = ok(t.dup(fd));
            i = i.wrapping_add(1);
        }

        ok(t.set_cursor(fd, seed as u64));

        let mut j = 0usize;
        while j < fds.len() {
            assert_eq!(ok(t.get(fds[j])).cursor, seed as u64);
            j = j.wrapping_add(1);
        }

        let mut k = 0usize;
        while k < fds.len() {
            assert!(t.close(fds[k]));
            k = k.wrapping_add(1);
        }

        seed = seed.wrapping_add(1);
    }

    assert_eq!(t.open_count(), 0);
}

#[test]
fn test_stats_tracking() {
    let t = fresh_table();
    let fd = ok(t.open(make_blob(12), open_flags::O_RDWR, 0, 0, 0));
    t.close(fd);
    let (o, c, _) = t.stats();
    assert_eq!(o, 1);
    assert_eq!(c, 1);
}

#[test]
fn test_reset_all() {
    let t = fresh_table();
    let fd = ok(t.open(make_blob(13), open_flags::O_RDWR, 0, 0, 0));
    assert_eq!(t.open_count(), 1);
    t.reset_all();
    assert_eq!(t.open_count(), 0);
    assert!(t.get(fd).is_err());
}

#[test]
fn test_set_size() {
    let t = fresh_table();
    let fd = ok(t.open(make_blob(14), open_flags::O_RDWR, 0, 0, 0));
    ok(t.set_size(fd, 8192));
    assert_eq!(ok(t.get(fd)).size, 8192);
    t.close(fd);
}

#[test]
fn test_open_flags_can_read_write() {
    assert!(open_flags::can_read(open_flags::O_RDONLY));
    assert!(!open_flags::can_write(open_flags::O_RDONLY));
    assert!(open_flags::can_read(open_flags::O_RDWR));
    assert!(open_flags::can_write(open_flags::O_RDWR));
    assert!(!open_flags::can_read(open_flags::O_WRONLY));
    assert!(open_flags::can_write(open_flags::O_WRONLY));
}

#[test]
fn test_scm_rights_owner_transfer_and_close_promotion() {
    let t = fresh_table();
    let blob = make_blob(21);
    let sender_fd = ok(t.open(blob, open_flags::O_RDWR, 4096, 1, 20));
    let staged_fd = ok(t.dup_checked_for_owner(sender_fd, 0));
    assert_eq!(ok(t.get(staged_fd)).owner_uid, 0);

    let receiver_fd = ok(t.dup_transferred(staged_fd, 9));
    assert_eq!(ok(t.get(receiver_fd)).owner_uid, 9);
    assert_eq!(ok(t.get(sender_fd)).owner_uid, 20);
    // Reject transfer of an active per-process handle that was not staged (`owner_uid != 0`).
    assert!(t.dup_transferred(receiver_fd, 33).is_err());

    // Closing the staged handle and canonical sender handle promotes receiver_fd
    // while preserving its owner_uid = 9.
    assert!(t.close(staged_fd));
    assert!(t.close(sender_fd));
    let survived = ok(t.get(receiver_fd));
    assert_eq!(survived.owner_uid, 9);
    assert_eq!(survived.blob_id, blob);
    assert_eq!(t.open_count_for(&blob), 1);
    assert!(t.close(receiver_fd));
    assert_eq!(t.open_count(), 0);
}

/// Descriptors come and go in every way there is: what the short searches find is what the whole table holds.
#[test]
fn no_descriptor_is_out_of_sight() {
    let mut table = alloc::boxed::Box::new(table_inner::ObjectFdTableInner::new());
    let mut random = 0x9E37_79B9_7F4A_7C15u64;
    let (mut most, mut least) = (0, usize::MAX);
    for turn in 0..60_000u32 {
        random = random.wrapping_mul(0xD1B5_4A32_D192_ED03).rotate_left(23);
        let any = |bits: u64| FD_RESERVED + (random >> bits) as u32 % (table.used().len() as u32 + 3);
        let (fd, other) = (any(8), any(20));
        // Mostly opens, then only closes, three times longer.
        let closes = if turn / 200 % 4 == 0 { 3 } else { 12 };
        match (random >> 40) % 12 {
            n if n < closes => drop(table.close_slot(fd)),
            9 => drop(table.dup_fd(fd)),
            10 => drop(table.dup2_fd(fd, other)),
            _ => drop(table.open_slot(make_blob(random as u8 % 5), open_flags::O_RDWR, 0, 0, 0, 0)),
        }
        let used = table.used().len();
        assert!(table.slots[used..].iter().all(|slot| slot.is_free()));
        assert!(used == 0 || !table.slots[used - 1].is_free());
        assert_eq!(table.open_count() as usize, table.slots.iter().filter(|slot| !slot.is_free()).count());
        (most, least) = (most.max(used), least.min(used));
    }
    assert!(most > 40 && least == 0, "{least}..{most}");
    table.reset();
    assert!(table.used().is_empty() && table.slots.iter().all(|slot| slot.is_free()));
}
