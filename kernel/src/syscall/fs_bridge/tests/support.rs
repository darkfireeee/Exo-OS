//! What these tests share.

use crate::fs::exofs::cache::BLOB_CACHE;
use crate::fs::exofs::syscall::object_fd::OBJECT_TABLE;

use super::super::{DIRENT64_HEADER_SIZE, fs_bridge_init};

pub(super) fn init_bridge() {
    unsafe {
        fs_bridge_init();
    }
    OBJECT_TABLE.reset_all();
    BLOB_CACHE.forget_everything();
}

pub(super) fn parse_dirent_names(buf: &[u8]) -> Vec<Vec<u8>> {
    let mut names = Vec::new();
    let mut off = 0usize;
    while off + DIRENT64_HEADER_SIZE <= buf.len() {
        let reclen = u16::from_le_bytes([buf[off + 16], buf[off + 17]]) as usize;
        if reclen == 0 || off + reclen > buf.len() {
            break;
        }
        let name_start = off + DIRENT64_HEADER_SIZE;
        let name_end = off + reclen;
        let mut cursor = name_start;
        while cursor < name_end && buf[cursor] != 0 {
            cursor += 1;
        }
        names.push(buf[name_start..cursor].to_vec());
        off += reclen;
    }
    names
}

pub(super) fn write_u32_hex(dst: &mut [u8], value: u32) -> usize {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut shift = 28u32;
    let mut out = 0usize;
    let mut started = false;

    loop {
        let nibble = ((value >> shift) & 0xF) as usize;
        if nibble != 0 || started || shift == 0 {
            dst[out] = HEX[nibble];
            out += 1;
            started = true;
        }
        if shift == 0 {
            break;
        }
        shift -= 4;
    }

    out
}
