use super::support::{
    close_fd, install_mock_disk, open_path, open_rdwr, read_at, reset_state, write_at,
};
use crate::fs::exofs::cache::blob_cache::BLOB_CACHE;
use crate::fs::exofs::syscall::saving::save_changes;

use crate::fs::exofs::syscall::object_fd::{open_flags, OBJECT_TABLE};
use std::vec::Vec;

fn ok<T, E: core::fmt::Debug>(res: Result<T, E>) -> T {
    match res {
        Ok(value) => value,
        Err(err) => panic!("unexpected error: {err:?}"),
    }
}

fn make_payload(seed: u8, len: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(len);
    let mut i = 0usize;
    while i < len {
        out.push(seed.wrapping_add(((i * 19) % 251) as u8));
        i = i.wrapping_add(1);
    }
    out
}

#[test]
fn virtio_backed_syscall_workflow_survives_cold_cache_appends() {
    reset_state();
    let _disk = install_mock_disk(512, 32_768);

    let mut paths = Vec::new();
    let mut expected = Vec::new();

    let mut i = 0usize;
    while i < 16 {
        let path = format!("/virtio/workflow/{i}");
        let payload = make_payload((0x10 + i) as u8, 256 + (i * 37));
        let fd = open_rdwr(&path);
        assert_eq!(write_at(fd, &payload, 0), payload.len());
        close_fd(fd);

        paths.push(path);
        expected.push(payload);
        i = i.wrapping_add(1);
    }

    save_changes().unwrap();
    BLOB_CACHE.forget_everything();
    OBJECT_TABLE.reset_all();

    let mut j = 0usize;
    while j < paths.len() {
        let fd = open_rdwr(&paths[j]);
        let suffix = make_payload((0x80 + j) as u8, 33 + j);
        let size = ok(OBJECT_TABLE.get(fd)).size;
        assert_eq!(write_at(fd, &suffix, size), suffix.len());
        expected[j].extend_from_slice(&suffix);
        close_fd(fd);
        j = j.wrapping_add(1);
    }

    save_changes().unwrap();
    BLOB_CACHE.forget_everything();
    OBJECT_TABLE.reset_all();

    let mut k = 0usize;
    while k < paths.len() {
        let fd = open_rdwr(&paths[k]);
        let size = ok(OBJECT_TABLE.get(fd)).size as usize;
        let read_back = read_at(fd, size, 0);
        assert_eq!(read_back, expected[k]);
        close_fd(fd);
        k = k.wrapping_add(1);
    }

    reset_state();
}

#[test]
fn virtio_backed_truncate_is_visible_after_reopen() {
    reset_state();
    let _disk = install_mock_disk(512, 8192);

    let path = "/virtio/truncate/visible";
    let payload = make_payload(0xA4, 1024);

    let fd = open_rdwr(path);
    assert_eq!(write_at(fd, &payload, 0), payload.len());
    close_fd(fd);

    save_changes().unwrap();
    BLOB_CACHE.forget_everything();
    OBJECT_TABLE.reset_all();

    let trunc_fd = open_path(path, open_flags::O_RDWR | open_flags::O_TRUNC);
    assert_eq!(ok(OBJECT_TABLE.get(trunc_fd)).size, 0);
    close_fd(trunc_fd);

    save_changes().unwrap();
    BLOB_CACHE.forget_everything();
    OBJECT_TABLE.reset_all();

    let reopened = open_rdwr(path);
    assert_eq!(ok(OBJECT_TABLE.get(reopened)).size, 0);
    let read_back = read_at(reopened, 64, 0);
    assert!(read_back.is_empty());
    close_fd(reopened);

    reset_state();
}
