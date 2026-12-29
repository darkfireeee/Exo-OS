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
    let fd = ok(t.open(make_blob(1), open_flags::O_RDWR, 0, 0));
    assert!(fd >= FD_RESERVED);
    assert!(t.close(fd));
}

#[test]
fn test_open_not_found_after_close() {
    let t = fresh_table();
    let fd = ok(t.open(make_blob(2), open_flags::O_RDONLY, 0, 0));
    t.close(fd);
    assert!(t.get(fd).is_err());
}

#[test]
fn test_blob_id_of() {
    let t = fresh_table();
    let blob = make_blob(3);
    let fd = ok(t.open(blob, open_flags::O_RDONLY, 0, 0));
    assert_eq!(ok(t.blob_id_of(fd)).0, blob.0);
    t.close(fd);
}

#[test]
fn test_open_count() {
    let t = fresh_table();
    assert_eq!(t.open_count(), 0);
    let fd1 = ok(t.open(make_blob(4), open_flags::O_RDWR, 0, 0));
    let fd2 = ok(t.open(make_blob(5), open_flags::O_RDWR, 0, 0));
    assert_eq!(t.open_count(), 2);
    t.close(fd1);
    assert_eq!(t.open_count(), 1);
    t.close(fd2);
    assert_eq!(t.open_count(), 0);
}

#[test]
fn test_set_cursor() {
    let t = fresh_table();
    let fd = ok(t.open(make_blob(6), open_flags::O_RDWR, 1024, 0));
    ok(t.set_cursor(fd, 512));
    assert_eq!(ok(t.get(fd)).cursor, 512);
    t.close(fd);
}

#[test]
fn test_advance_cursor() {
    let t = fresh_table();
    let fd = ok(t.open(make_blob(7), open_flags::O_RDWR, 4096, 0));
    ok(t.advance_cursor(fd, 100));
    assert_eq!(ok(t.get(fd)).cursor, 100);
    ok(t.advance_cursor(fd, 200));
    assert_eq!(ok(t.get(fd)).cursor, 300);
    t.close(fd);
}

/// A large read takes its place first, and corrects it at the end: not if another thread has moved it meanwhile.
#[test]
fn a_place_is_only_corrected_where_it_was_left() {
    let t = fresh_table();
    let fd = ok(t.open(make_blob(7), open_flags::O_RDWR, 4096, 0));
    ok(t.set_cursor(fd, 4096));
    ok(t.move_cursor(fd, 4096, 100));
    assert_eq!(ok(t.get(fd)).cursor, 100);
    ok(t.move_cursor(fd, 4096, 0));
    assert_eq!(ok(t.get(fd)).cursor, 100);
    t.close(fd);
    assert!(t.move_cursor(fd, 100, 0).is_err());
}

#[test]
fn test_check_readable_rdonly() {
    let t = fresh_table();
    let fd = ok(t.open(make_blob(8), open_flags::O_RDONLY, 0, 0));
    assert!(t.check_readable(fd).is_ok());
    assert!(t.check_writable(fd).is_err());
    t.close(fd);
}

#[test]
fn test_check_writable_wronly() {
    let t = fresh_table();
    let fd = ok(t.open(make_blob(9), open_flags::O_WRONLY, 0, 0));
    assert!(t.check_writable(fd).is_ok());
    assert!(t.check_readable(fd).is_err());
    t.close(fd);
}

#[test]
fn test_invalid_flags_rejected() {
    let t = fresh_table();
    let r = t.open(make_blob(10), 0xDEAD_BEEF, 0, 0);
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
    let fd = ok(t.open(make_blob(11), open_flags::O_RDWR, 0, 0));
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
fn test_set_status_flags_updates_shared_description() {
    let t = fresh_table();
    let fd = ok(t.open(make_blob(16), open_flags::O_RDWR, 0, 0));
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
        let fd = t.open(make_blob(seed as u8), open_flags::O_RDWR, 0, 0);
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
fn test_reset_all() {
    let t = fresh_table();
    let fd = ok(t.open(make_blob(13), open_flags::O_RDWR, 0, 0));
    assert_eq!(t.open_count(), 1);
    t.reset_all();
    assert_eq!(t.open_count(), 0);
    assert!(t.get(fd).is_err());
}

#[test]
fn test_set_size() {
    let t = fresh_table();
    let fd = ok(t.open(make_blob(14), open_flags::O_RDWR, 0, 0));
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
    let sender_fd = ok(t.open(blob, open_flags::O_RDWR, 4096, 20));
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

/// Descriptors come and go in every way there is: the lists say what a plain list of them says.
#[test]
fn no_descriptor_is_out_of_sight() {
    use crate::security::shares::Asker;
    let mut table = alloc::boxed::Box::new(table_inner::ObjectFdTableInner::new());
    let asker = Asker::of(0);
    // Each descriptor with its file, and the opened file that it shares.
    let mut model: alloc::vec::Vec<(u32, u8, u64)> = alloc::vec::Vec::new();
    let mut random = 0x9E37_79B9_7F4A_7C15u64;
    let mut most = 0;
    for turn in 0..40_000u64 {
        random = random.wrapping_mul(0xD1B5_4A32_D192_ED03).rotate_left(23);
        let any = (random >> 8) as usize % model.len().max(1);
        // Mostly opens, then mostly closes.
        let closes = if turn / 400 % 4 == 0 { 3 } else { 9 };
        match (random >> 40) % 12 {
            n if n < closes => {
                if !model.is_empty() {
                    let (fd, ..) = model.swap_remove(any);
                    assert!(table.close_slot(fd) && !table.close_slot(fd));
                }
            }
            9..=10 if !model.is_empty() => {
                let (fd, blob, cursor) = model[any];
                model.push((ok(table.dup_fd_with_owner(fd, 7, asker)), blob, cursor));
            }
            _ => {
                let blob = random as u8 % 5;
                let fd = ok(table.open_slot(make_blob(blob), open_flags::O_RDWR, 0, 7, asker));
                ok(table.change(fd, |entry| entry.cursor = turn));
                model.push((fd, blob, turn));
            }
        }
        most = most.max(model.len());
        if turn % 64 == 0 {
            assert!(table.is_sound(), "turn {turn}");
            for &(fd, blob, cursor) in &model {
                let entry = ok(table.get_entry(fd));
                assert_eq!((entry.fd, entry.blob_id, entry.cursor), (fd, make_blob(blob), cursor));
            }
            for blob in 0..5 {
                assert_eq!(table.of(&make_blob(blob)).count(), model.iter().filter(|(_, other, _)| *other == blob).count());
            }
        }
    }
    assert!(most > 200, "{most}");
    model.iter().for_each(|&(fd, ..)| assert!(table.close_slot(fd)));
    assert!(table.is_sound() && table.open_count() == 0);
}

/// As many as the table can hold, and one more.
#[test]
fn the_table_has_an_end() {
    use crate::security::shares::Asker;
    let mut table = alloc::boxed::Box::new(table_inner::ObjectFdTableInner::new());
    let asker = Asker::of(0);
    let blob = |i: usize| BlobId(*blake3::hash(&i.to_le_bytes()).as_bytes());
    let all: alloc::vec::Vec<u32> = (0..entry::MAX_FDS).map_while(|i| table.open_slot(blob(i), open_flags::O_RDONLY, 0, 7, asker).ok()).collect();
    assert_eq!(all.len(), entry::MAX_FDS);
    assert!(table.open_slot(blob(0), open_flags::O_RDONLY, 0, 7, asker).is_err());
    assert!(table.close_slot(all[500]));
    assert_eq!(table.open_slot(blob(1), open_flags::O_RDONLY, 0, 7, asker).ok(), Some(all[500]));
    assert!(table.get_entry(u32::MAX).is_err() && table.get_entry(entry::MAX_FDS as u32 + entry::FD_RESERVED).is_err());
}

/// A fault of the kernel comes in the middle of a change: what is open stays open, with its place in the file, and the rest is right.
#[test]
fn a_table_that_was_cut_is_put_in_order() {
    use crate::security::shares::Asker;
    let mut table = alloc::boxed::Box::new(table_inner::ObjectFdTableInner::new());
    let asker = Asker::of(0);
    let mut random = 0x1234_5678_9ABC_DEF1u64;
    let mut next = move || {
        random = random.wrapping_mul(0xD1B5_4A32_D192_ED03).rotate_left(23);
        (random >> 7) as usize
    };
    let mut model: alloc::vec::Vec<(u32, u8, u64)> = alloc::vec::Vec::new();
    for turn in 0..300u64 {
        for _ in 0..20 {
            let any = next() % model.len().max(1);
            match next() % 5 {
                0 | 1 if !model.is_empty() => {
                    let (fd, blob, cursor) = model[any];
                    model.push((ok(table.dup_fd_with_owner(fd, 7, asker)), blob, cursor));
                }
                2 if model.len() > 60 => assert!(table.close_slot(model.swap_remove(any).0)),
                _ => {
                    let blob = next() as u8 % 5;
                    let fd = ok(table.open_slot(make_blob(blob), [open_flags::O_RDONLY, open_flags::O_RDWR][next() % 2], 0, 7, asker));
                    ok(table.change(fd, |entry| entry.cursor = turn));
                    model.push((fd, blob, turn));
                }
            }
        }
        table.break_what_is_derived(&mut next, turn as usize % 40);
        table.put_in_order();
        assert!(table.is_sound(), "turn {turn}");
        assert_eq!(table.open_count() as usize, model.len());
        for &(fd, blob, cursor) in &model {
            let entry = ok(table.get_entry(fd));
            assert_eq!((entry.fd, entry.blob_id, entry.cursor), (fd, make_blob(blob), cursor));
        }
    }
    model.iter().for_each(|&(fd, ..)| assert!(table.close_slot(fd)));
    assert!(table.is_sound() && table.open_count() == 0);
}
