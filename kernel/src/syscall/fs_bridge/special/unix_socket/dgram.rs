//! # syscall/fs_bridge/special/unix_socket/dgram.rs — `AF_UNIX` `SOCK_DGRAM` packet queues & `sendto`/`recvfrom`

use alloc::vec::Vec;

use crate::fs::exofs::core::BlobId;
use crate::fs::exofs::syscall::object_fd::OBJECT_TABLE;
use crate::syscall::fs_bridge::*;
use crate::syscall::validation::copy_to_user;

use super::super::waiting::{Account, Charge};
use super::state::{
    Patience,    check_and_scope_abstract_unix_addr, check_may_talk, is_abstract_unix_addr, parse_sockaddr_un_path,
    write_sockaddr_un,
};

pub(super) const MAX_DGRAM_QUEUE_PACKETS: usize = 64;
pub(super) const MAX_DGRAM_PACKET_SIZE: usize = 65536;

#[inline]
pub(super) fn dgram_queue_len(blob_id: BlobId) -> usize {
    UNIX_SOCKET_META.lock().iter().find(|m| m.blob_id == blob_id).map_or(0, |m| m.letters.len())
}

#[inline]
pub fn dgram_next_packet_len(blob_id: BlobId) -> usize {
    let table = UNIX_SOCKET_META.lock();
    let first = table.iter().find(|m| m.blob_id == blob_id).and_then(|m| m.letters.front());
    first.map_or(0, |letter| letter.data.len())
}

/// Closes what travelled with a letter that nobody keeps.
pub(super) fn close_letter(letter: UnixDgramPacket) {
    for (handle, _) in letter.fds {
        // The other end of it may already be gone.
        let _was_open = close_object_handle_with_cleanup(handle);
    }
}

/// The next letter of `blob_id`. With `consume` it leaves the socket, and its descriptors are with the caller;
/// without, what comes is a copy that carries none.
pub(super) fn take_letter(blob_id: BlobId, consume: bool) -> Result<Option<UnixDgramPacket>, FsBridgeError> {
    let mut table = UNIX_SOCKET_META.lock();
    let Some(socket) = table.iter_mut().find(|m| m.blob_id == blob_id) else {
        return Ok(None);
    };
    if consume {
        return Ok(socket.letters.pop_front());
    }
    let Some(first) = socket.letters.front() else { return Ok(None) };
    let mut copy = UnixDgramPacket { sender_path: Vec::new(), data: Vec::new(), fds: Vec::new(), sender_pid: first.sender_pid, charge: None };
    copy.data.try_reserve_exact(first.data.len()).map_err(|_| FsBridgeError::NoMemory)?;
    copy.data.extend_from_slice(&first.data);
    copy.sender_path.try_reserve_exact(first.sender_path.len()).map_err(|_| FsBridgeError::NoMemory)?;
    copy.sender_path.extend_from_slice(&first.sender_path);
    Ok(Some(copy))
}

/// The program could not be given this letter: it is the next one again.
pub(super) fn put_letter_back(blob_id: BlobId, letter: UnixDgramPacket) {
    let mut table = UNIX_SOCKET_META.lock();
    let socket = table.iter_mut().find(|m| m.blob_id == blob_id);
    if let Some(socket) = socket {
        if socket.letters.try_reserve(1).is_ok() {
            socket.letters.push_front(letter);
            return;
        }
    }
    drop(table);
    close_letter(letter);
}

/// Puts a letter in the box of `target`, if that socket is still there and takes letters. `Ok(false)`: its box is full.
/// The descriptors of `fds` go with the letter, and are only taken from the caller if it goes.
fn drop_letter(
    target: BlobId,
    account: Account,
    sender_path: &[u8],
    data: &[u8],
    fds: &mut Vec<(u32, u32)>,
    pid: u32,
) -> Result<bool, FsBridgeError> {
    let mut letter = UnixDgramPacket { sender_path: Vec::new(), data: Vec::new(), fds: Vec::new(), sender_pid: pid, charge: None };
    letter.data.try_reserve_exact(data.len()).map_err(|_| FsBridgeError::NoMemory)?;
    letter.data.extend_from_slice(data);
    letter.sender_path.try_reserve_exact(sender_path.len()).map_err(|_| FsBridgeError::NoMemory)?;
    letter.sender_path.extend_from_slice(sender_path);
    let mut table = UNIX_SOCKET_META.lock();
    let socket = table.iter_mut().find(|m| m.blob_id == target && m.sock_type == 2);
    let Some(socket) = socket else {
        return Err(FsBridgeError::ConnRefused);
    };
    if socket.letters.len() >= MAX_DGRAM_QUEUE_PACKETS {
        return Ok(false);
    }
    let Some(charge) = Charge::new(account, data.len(), socket.letters.is_empty()) else {
        return Ok(false);
    };
    letter.charge = Some(charge);
    socket.letters.try_reserve(1).map_err(|_| FsBridgeError::NoMemory)?;
    letter.fds = core::mem::take(fds);
    socket.letters.push_back(letter);
    Ok(true)
}

pub(super) fn dgram_send_to_blob(
    self_blob: BlobId,
    target_blob: BlobId,
    data: &[u8],
    nonblock: bool,
    nosignal: bool,
    pid: u32,
) -> Result<i64, FsBridgeError> {
    send_letter(self_blob, target_blob, data, &mut Vec::new(), nonblock, nosignal, pid)
}

/// Sends one letter, and waits for room if the caller may.
pub(super) fn send_letter(
    self_blob: BlobId,
    target_blob: BlobId,
    data: &[u8],
    fds: &mut Vec<(u32, u32)>,
    nonblock: bool,
    nosignal: bool,
    pid: u32,
) -> Result<i64, FsBridgeError> {
    if data.len() > MAX_DGRAM_PACKET_SIZE {
        return Err(FsBridgeError::MsgSize);
    }
    if target_blob == BlobId([0u8; 32]) {
        return Err(FsBridgeError::NotConnected);
    }
    let (sender_path, account) = UNIX_SOCKET_META
        .lock()
        .iter()
        .find(|m| m.blob_id == self_blob)
        .map(|m| (m.bound_path.clone(), m.account))
        .unwrap_or_default();
    let mut patience = Patience::sending(self_blob);
    loop {
        let gen = io_wait_gen();
        match drop_letter(target_blob, account, &sender_path, data, fds, pid) {
            Ok(true) => {
                notify_io_event(Some(target_blob));
                return Ok(data.len() as i64);
            }
            Ok(false) => {}
            Err(FsBridgeError::ConnRefused) => {
                if !nosignal {
                    let _ = crate::process::signal::delivery::send_signal_to_pid(
                        crate::process::core::pid::Pid(pid),
                        crate::process::signal::default::Signal::SIGPIPE,
                    );
                }
                return Err(FsBridgeError::ConnRefused);
            }
            Err(error) => return Err(error),
        }
        if nonblock {
            return Err(FsBridgeError::WouldBlock);
        }
        patience.wait(None, gen)?;
    }
}

pub(super) fn dgram_read_to_user(
    blob_id: BlobId,
    buf_ptr: u64,
    count: usize,
    consume: bool,
    nonblock: bool,
    flags: u32,
    addr_ptr: u64,
    addr_len_ptr: u64,
) -> Result<i64, FsBridgeError> {
    if count != 0 && buf_ptr == 0 {
        return Err(FsBridgeError::Fault);
    }
    let mut patience = Patience::receiving(blob_id);
    loop {
        let gen = io_wait_gen();
        if let Some(pkt) = take_letter(blob_id, consume)? {
            let full_len = pkt.data.len();
            let copy_len = full_len.min(count);
            if copy_len != 0 {
                if copy_to_user(buf_ptr as *mut u8, pkt.data.as_ptr(), copy_len).is_err() {
                    if consume {
                        put_letter_back(blob_id, pkt);
                    }
                    return Err(FsBridgeError::Fault);
                }
            }
            if addr_ptr != 0 && addr_len_ptr != 0 {
                write_sockaddr_un(addr_ptr, addr_len_ptr, &pkt.sender_path)?;
            }
            if consume {
                // `read` has no place for descriptors.
                close_letter(pkt);
                notify_io_event(Some(blob_id));
            }
            let reported = if (flags & 0x20) != 0 { full_len } else { copy_len };
            return Ok(reported as i64);
        }
        if socket_is_read_shutdown(blob_id) {
            return Ok(0);
        }
        if nonblock {
            return Err(FsBridgeError::WouldBlock);
        }
        patience.wait(None, gen)?;
    }
}

/// Where a letter of `from` goes: the name that the program gives, or the socket that it is connected to.
pub(super) fn letter_target(from: BlobId, addr_ptr: u64, addr_len: u64, pid: u32) -> Result<BlobId, FsBridgeError> {
    if addr_ptr == 0 {
        let peer = socket_peer_blob(from)?;
        return if peer == BlobId([0u8; 32]) { Err(FsBridgeError::NotConnected) } else { Ok(peer) };
    }
    let mut normalized = parse_sockaddr_un_path(addr_ptr, addr_len)?;
    check_and_scope_abstract_unix_addr(pid, &mut normalized, crate::syscall::numbers::SYS_SENDTO as u32)?;
    let is_abstract = is_abstract_unix_addr(&normalized);
    check_may_talk(&normalized, pid)?;
    let found = UNIX_DGRAM_ENDPOINTS.lock().iter().find(|(p, _)| *p == normalized).map(|(_, b)| *b);
    match found {
        Some(target) => Ok(target),
        None if is_abstract || path_entry(&normalized).is_ok() => Err(FsBridgeError::ConnRefused),
        None => Err(FsBridgeError::NotFound),
    }
}

/// `sendto` on `AF_UNIX` socket (`SOCK_STREAM` and `SOCK_DGRAM`).
pub fn fs_unix_sendto(
    fd: u32,
    buf_ptr: u64,
    len: usize,
    flags: u32,
    addr_ptr: u64,
    addr_len: u64,
    pid: u32,
) -> Result<i64, FsBridgeError> {
    if len != 0 && buf_ptr == 0 {
        return Err(FsBridgeError::Fault);
    }
    let resolved = resolve_fd(pid, fd)?;
    let entry = OBJECT_TABLE
        .get(resolved.handle)
        .map_err(exofs_to_bridge_error)?;
    if !is_pseudo_blob(&entry.blob_id, PSEUDO_SOCKET_TAG) {
        return Err(FsBridgeError::Invalid);
    }
    let nonblock = ((resolved.flags | entry.flags) & O_NONBLOCK) != 0 || (flags & 0x40) != 0;
    let nosignal = (flags & 0x4000) != 0;
    // Nothing is kept for more than can go: a letter goes whole, a stream takes what it has room for.
    let len = if !socket_is_dgram(entry.blob_id) {
        len.min(SOCKET_MAX_CAPACITY)
    } else if len > MAX_DGRAM_PACKET_SIZE {
        return Err(FsBridgeError::MsgSize);
    } else {
        len
    };
    let input = if len == 0 {
        Vec::new()
    } else {
        read_user_bytes(buf_ptr, len)?
    };

    if socket_is_dgram(entry.blob_id) {
        if socket_is_write_shutdown(entry.blob_id) {
            if !nosignal {
                let _ = crate::process::signal::delivery::send_signal_to_pid(
                    crate::process::core::pid::Pid(pid),
                    crate::process::signal::default::Signal::SIGPIPE,
                );
            }
            return Err(FsBridgeError::BrokenPipe);
        }
        let target_blob = letter_target(entry.blob_id, addr_ptr, addr_len, pid)?;
        return dgram_send_to_blob(entry.blob_id, target_blob, &input, nonblock, nosignal, pid);
    }

    if addr_ptr != 0 {
        return Err(FsBridgeError::IsConn);
    }
    write_unix_socket_bytes(entry.blob_id, &input, flags, nonblock, pid)
}

/// `recvfrom` on `AF_UNIX` socket (`SOCK_STREAM` and `SOCK_DGRAM`).
pub fn fs_unix_recvfrom(
    fd: u32,
    buf_ptr: u64,
    len: usize,
    flags: u32,
    addr_ptr: u64,
    addr_len_ptr: u64,
    pid: u32,
) -> Result<i64, FsBridgeError> {
    let resolved = resolve_fd(pid, fd)?;
    let entry = OBJECT_TABLE
        .get(resolved.handle)
        .map_err(exofs_to_bridge_error)?;
    if !is_pseudo_blob(&entry.blob_id, PSEUDO_SOCKET_TAG) {
        return Err(FsBridgeError::Invalid);
    }
    let consume = (flags & 0x02) == 0;
    let nonblock = ((resolved.flags | entry.flags) & O_NONBLOCK) != 0 || (flags & 0x40) != 0;
    if socket_is_dgram(entry.blob_id) {
        return dgram_read_to_user(
            entry.blob_id,
            buf_ptr,
            len,
            consume,
            nonblock,
            flags,
            addr_ptr,
            addr_len_ptr,
        );
    }
    let n = socket_read_to_user(entry.blob_id, buf_ptr, len, consume, nonblock)?;
    if addr_ptr != 0 && addr_len_ptr != 0 {
        let peer_path = UNIX_SOCKET_META
            .lock()
            .iter()
            .find(|m| m.blob_id == entry.blob_id)
            .map(|m| m.peer_path.clone())
            .unwrap_or_default();
        write_sockaddr_un(addr_ptr, addr_len_ptr, &peer_path)?;
    }
    Ok(n)
}
