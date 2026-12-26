use crate::fs::exofs::syscall::object_fd::ObjectFdTable;
use crate::fs::exofs::core::{BlobId, DiskOffset, EpochId, ExofsError};

use crate::fs::exofs::syscall::object_fd::{open_flags};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::vec::Vec;

fn ok<T, E: core::fmt::Debug>(res: Result<T, E>) -> T {
    match res {
        Ok(value) => value,
        Err(err) => panic!("unexpected error: {err:?}"),
    }
}

fn make_blob(seed: u8) -> BlobId {
    BlobId([seed; 32])
}

fn make_payload(seed: u8, len: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(len);
    let mut i = 0usize;
    while i < len {
        out.push(seed.wrapping_add((i % 251) as u8));
        i += 1;
    }
    out
}

fn fresh_fd_table() -> &'static ObjectFdTable {
    static TABLE: ObjectFdTable = ObjectFdTable::new_const();
    TABLE.reset_all();
    &TABLE
}

#[test]
fn object_fd_dup_keeps_shared_cursor_and_blob_identity() {
    let table = fresh_fd_table();
    let blob = make_blob(0x33);

    let fd = ok(table.open(blob, open_flags::O_RDWR, 4096, 12, 99));
    let dup = ok(table.dup(fd));

    ok(table.set_cursor(fd, 512));

    let original = ok(table.get(fd));
    let duplicate = ok(table.get(dup));

    assert_eq!(original.cursor, 512);
    assert_eq!(duplicate.cursor, 512);
    assert_eq!(original.blob_id, blob);
    assert_eq!(duplicate.blob_id, blob);
}
