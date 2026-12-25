//! # syscall/together/net.rs — The bytes of network sockets
//!
//! The calls are the ordinary ones (`net_bridge/ops_io.rs`). The memory of the server that they copy to and from is
//! kept in place by its own lock (`lock_pt`), and each connection has one for those that read it and one for those that
//! write to it. The questions to the server go as in `messages.rs`. All of them are alone before they sleep.

use crate::arch::x86_64::together;
use crate::fs::exofs::core::BlobId;
use crate::syscall::net_bridge;
use crate::syscall::numbers::*;
use crate::syscall::table::fs::{sys_net_ready, sys_recvfrom, sys_sendto};
use exo_wire::net::NET_INLINE_DATA_MAX;

const MSG_DONTWAIT: u32 = 0x40;
/// Of the longest address of a socket.
const ADDRESS: usize = 28;

/// What goes by a message must be there before the question: the answer comes once.
fn has(address: u64, len: usize, is_write: bool) -> bool {
    together::memory().is_some_and(|space| together::has(space, address, len, is_write))
}

/// The other bytes may be anywhere: see `validation::user_piece`.
fn can_receive(buffer: u64, len: usize) -> bool {
    has(buffer, len.min(NET_INLINE_DATA_MAX), true)
}

pub fn read(blob: BlobId, buffer: u64, len: usize, is_nonblocking: bool) -> Option<i64> {
    let flags = if is_nonblocking { MSG_DONTWAIT } else { 0 };
    can_receive(buffer, len).then(|| net_bridge::bridge_result(net_bridge::net_recvfrom_blob(blob, buffer, len, flags, 0, 0)))
}

pub fn write(blob: BlobId, buffer: u64, len: usize, is_nonblocking: bool) -> Option<i64> {
    let flags = if is_nonblocking { MSG_DONTWAIT } else { 0 };
    has(buffer, len, false).then(|| net_bridge::bridge_result(net_bridge::net_sendto_blob(blob, buffer, len, flags, 0, 0)))
}

/// `sendto`, `recvfrom` or `SYS_NET_READY`.
pub fn call(nr: u64, [a, b, c, d, e, f]: [u64; 6]) -> Option<i64> {
    let len = c as usize;
    match nr {
        SYS_SENDTO if has(b, len, false) && (e == 0 || f <= 128 && has(e, f as usize, false)) => Some(sys_sendto(a, b, c, d, e, f)),
        SYS_RECVFROM if can_receive(b, len) && (f == 0 || has(f, 4, true)) && (e == 0 || has(e, ADDRESS, true)) => {
            Some(sys_recvfrom(a, b, c, d, e, f))
        }
        SYS_NET_READY if b <= 1024 && has(a, 4 * b as usize, false) => Some(sys_net_ready(a, b, c, d, e, f)),
        _ => None,
    }
}
