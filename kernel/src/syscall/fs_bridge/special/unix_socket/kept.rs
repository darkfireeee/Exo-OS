//! What a local socket is, for the kernel that comes after this one (`exophoenix/heritage/`), in plain words.

use alloc::collections::VecDeque;
use alloc::vec::Vec;

use super::state::{UnixSocketMeta, SOCKET_ANCILLARY_FDS, UNIX_DGRAM_ENDPOINTS, UNIX_LISTENERS, UNIX_SOCKET_META};
use crate::exophoenix::heritage::{pack, unpack};
use crate::fs::exofs::core::BlobId;
use crate::security::shares::{account_of, Charge, Kind};
use crate::syscall::fs_bridge::FsBridgeError;

const SHUT_READ: u64 = 1;
const SHUT_WRITE: u64 = 2;
const PEER_SHUT: u64 = 4;
const REUSES: u64 = 8;
const HAS_PEER: u64 = 16;
/// Words before the two paths.
const FIXED: usize = 12;

/// Why this socket cannot go on with another kernel. `None`: it can, with the one at its other end.
pub fn what_holds_it_back(socket: &BlobId) -> Option<&'static str> {
    if UNIX_LISTENERS.lock().iter().any(|listener| listener.listener_blob == *socket || listener.pending.contains(socket)) {
        return Some("il attend des connexions");
    }
    if UNIX_DGRAM_ENDPOINTS.lock().iter().any(|endpoint| endpoint.1 == *socket) {
        return Some("il attend des messages");
    }
    if SOCKET_ANCILLARY_FDS.lock().iter().any(|waiting| waiting.0 == *socket) {
        return Some("un fichier ouvert est en route vers lui");
    }
    match UNIX_SOCKET_META.lock().get(socket) {
        Some(meta) if meta.letters.is_empty() => None,
        Some(_) => Some("un message est en route vers lui"),
        None => Some("une de ses connexions n'existe plus"),
    }
}

pub fn to_be_kept(socket: &BlobId) -> Option<Vec<u64>> {
    let table = UNIX_SOCKET_META.lock();
    let meta = table.get(socket)?;
    let flag = |is_set: bool, flag: u64| if is_set { flag } else { 0 };
    let flags = flag(meta.shutdown_rd, SHUT_READ) | flag(meta.shutdown_wr, SHUT_WRITE) | flag(meta.peer_shutdown_wr, PEER_SHUT)
        | flag(meta.reuseaddr, REUSES) | flag(meta.peer.is_some(), HAS_PEER);
    let (peer_pid, peer_uid, peer_gid) = meta.peer.unwrap_or_default();
    let mut words = Vec::from([
        meta.sock_type as u64, flags, meta.cred_pid.into(), meta.cred_uid.into(), meta.cred_gid.into(), peer_pid.into(), peer_uid.into(), peer_gid.into(),
        meta.rcvbuf.into(), meta.sndbuf.into(), meta.rcv_timeout_ns, meta.snd_timeout_ns,
    ]);
    words.extend(pack(&meta.bound_path));
    words.extend(pack(&meta.peer_path));
    Some(words)
}

/// A socket that the kernel before this one had.
pub fn take_back(socket: BlobId, words: &[u64]) -> Result<(), FsBridgeError> {
    let invalid = FsBridgeError::Invalid;
    let (fixed, paths) = words.split_first_chunk::<FIXED>().ok_or(invalid)?;
    let first = 1 + paths.first().map_or(0, |&size| (size as usize).div_ceil(8));
    let (bound, other) = paths.split_at_checked(first).ok_or(FsBridgeError::Invalid)?;
    let [kind, flags, pid, uid, gid, peer_pid, peer_uid, peer_gid, rcvbuf, sndbuf, rcv_timeout_ns, snd_timeout_ns] = *fixed;
    let [pid, uid, gid, peer_pid, peer_uid, peer_gid, rcvbuf, sndbuf] = [pid, uid, gid, peer_pid, peer_uid, peer_gid, rcvbuf, sndbuf].map(|word| word as u32);
    let mut table = UNIX_SOCKET_META.lock();
    // It had its place already.
    let place = Charge::new(account_of(uid), Kind::LocalSockets, 1, true).ok_or(FsBridgeError::NoMemory)?;
    table.insert(UnixSocketMeta {
        blob_id: socket,
        sock_type: kind as i32,
        bound_path: unpack(bound).ok_or(FsBridgeError::Invalid)?,
        peer_path: unpack(other).ok_or(FsBridgeError::Invalid)?,
        shutdown_rd: flags & SHUT_READ != 0,
        shutdown_wr: flags & SHUT_WRITE != 0,
        peer_shutdown_wr: flags & PEER_SHUT != 0,
        cred_pid: pid,
        cred_uid: uid,
        cred_gid: gid,
        peer: (flags & HAS_PEER != 0).then_some((peer_pid, peer_uid, peer_gid)),
        reuseaddr: flags & REUSES != 0,
        rcvbuf,
        sndbuf,
        rcv_timeout_ns,
        snd_timeout_ns,
        letters: VecDeque::new(),
        account: account_of(uid),
        _place: place,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::syscall::fs_bridge::special::pseudo_blob::pseudo_blob_id;
    use crate::syscall::fs_bridge::PSEUDO_SOCKET_TAG;

    #[test]
    fn a_socket_is_the_same_for_the_next_kernel() {
        let socket = pseudo_blob_id(PSEUDO_SOCKET_TAG, 0xFFFF_0101);
        assert!(to_be_kept(&socket).is_none() && what_holds_it_back(&socket).is_some());
        // Each number in its place, and paths of any length.
        let numbers: Vec<u64> = (0..FIXED as u64).map(|i| if i == 1 { SHUT_WRITE | REUSES | HAS_PEER } else { 100 + i }).collect();
        for (bound, other) in [(&b""[..], &b""[..]), (b"/tmp/a", b""), (b"", b"/run/service"), (b"12345678", b"123456789")] {
            let words = [numbers.clone(), pack(bound), pack(other)].concat();
            take_back(socket, &words).unwrap();
            assert!(what_holds_it_back(&socket).is_none());
            assert_eq!(to_be_kept(&socket).unwrap(), words);
            let table = UNIX_SOCKET_META.lock();
            let meta = table.get(&socket).unwrap();
            assert!(meta.shutdown_wr && meta.reuseaddr && !meta.shutdown_rd && !meta.peer_shutdown_wr && meta.peer == Some((105, 106, 107)));
            assert!(meta.bound_path == bound && meta.peer_path == other);
        }
        super::super::state::remove_unix_socket_meta(socket);
        // Words that say nothing.
        for size in 0..FIXED {
            assert!(take_back(socket, &numbers[..size]).is_err());
        }
        assert!(take_back(socket, &[&numbers[..], &[u64::MAX, 1]].concat()).is_err());
    }
}
