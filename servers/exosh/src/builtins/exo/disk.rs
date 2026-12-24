//! `exo disk check` and `exo disk repair` (`SYS_EXOFS_DISK_CHECK`).
use exo_syscall_abi as syscall;

use crate::util::{bytes_eq, first_token, write_all, write_i64};

pub(super) fn handle_exo_disk(args: &[u8]) {
    let (what, _) = first_token(args);
    let mut flags = syscall::DISK_CHECK_START;
    if bytes_eq(what, b"repair") {
        flags |= syscall::DISK_CHECK_REPAIR;
    } else if !bytes_eq(what, b"check") {
        write_all(b"usage: exo disk check | repair\n");
        return;
    }
    let mut text = [0u8; 4096];
    loop {
        // SAFETY: `text` is writable for its whole size.
        let got = unsafe { syscall::syscall3(syscall::SYS_EXOFS_DISK_CHECK, flags, text.as_mut_ptr() as u64, text.len() as u64) };
        if got < 0 {
            write_all(b"exo disk: errno ");
            write_i64(got);
            write_all(b"\n");
            return;
        }
        let more = got as u64 & syscall::DISK_CHECK_MORE != 0;
        write_all(&text[..(got as u64 & 0xFFFF_FFFF) as usize]);
        if !more {
            return;
        }
        flags = 0;
    }
}
