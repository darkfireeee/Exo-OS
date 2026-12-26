//! # syscall/together/messages.rs — Messages between programs and servers
//!
//! The calls are the ordinary ones. What they touch has a lock each: the mailboxes, the table of those that wait for an
//! answer, the services and their rights. One that has to sleep is alone from then on (`kernel_lock::be_alone`), and
//! looks again before it does.
//!
//! The memory of the program is checked first: a message that has left its mailbox must find its place.

use crate::arch::x86_64::together;
use crate::ipc::core::constants::MAX_MSG_SIZE;
use crate::syscall::numbers::*;
use crate::syscall::table::ipc::{is_message_waiting, normalize_ipc_recv_args, sys_exo_ipc_call, sys_exo_ipc_recv, sys_exo_ipc_recv_nb, sys_exo_ipc_send};

/// One that finds nothing only sleeps: it goes there at once.
pub fn is_worth_it(nr: u64, &[endpoint, buffer, len, flags, ..]: &[u64; 6]) -> bool {
    match nr {
        SYS_EXO_IPC_RECV | SYS_EXO_IPC_RECV_NB => is_message_waiting(normalize_ipc_recv_args(endpoint, buffer, len, flags).0),
        SYS_EXO_IPC_SEND | SYS_EXO_IPC_CALL => true,
        _ => false,
    }
}

fn is_there(address: u64, len: u64, is_write: bool) -> bool {
    len <= MAX_MSG_SIZE as u64 && together::memory().is_some_and(|space| together::has(space, address, len as usize, is_write))
}

pub fn call(nr: u64, [a, b, c, d, e, f]: [u64; 6]) -> Option<i64> {
    match nr {
        SYS_EXO_IPC_SEND if is_there(b, c, false) => Some(sys_exo_ipc_send(a, b, c, d, e, f)),
        SYS_EXO_IPC_CALL if is_there(b, c, false) && is_there(d, e, true) => Some(sys_exo_ipc_call(a, b, c, d, e, f)),
        SYS_EXO_IPC_RECV | SYS_EXO_IPC_RECV_NB => {
            let (_, buffer, len, _) = normalize_ipc_recv_args(a, b, c, d);
            if !is_there(buffer, len.min(MAX_MSG_SIZE as u64), true) {
                return None;
            }
            Some(if nr == SYS_EXO_IPC_RECV { sys_exo_ipc_recv(a, b, c, d, e, f) } else { sys_exo_ipc_recv_nb(a, b, c, d, e, f) })
        }
        _ => None,
    }
}
