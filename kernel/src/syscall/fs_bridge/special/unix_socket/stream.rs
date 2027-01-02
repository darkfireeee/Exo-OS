//! # syscall/fs_bridge/special/unix_socket/stream.rs — `AF_UNIX` connection lifecycle & stream I/O

use alloc::vec::Vec;

use crate::fs::exofs::cache::BLOB_CACHE;
use crate::fs::exofs::core::BlobId;
use crate::fs::exofs::syscall::object_fd::{open_flags, OBJECT_TABLE};
use crate::syscall::fs_bridge::*;
use crate::syscall::validation::write_user_typed;

use crate::security::shares::account_of_process;
use super::dgram::{dgram_read_to_user, dgram_send_to_blob};
use super::state::{
    Patience,
    check_and_scope_abstract_unix_addr, check_may_talk, note_peer, is_abstract_unix_addr, parse_sockaddr_un_path,
    process_uid_gid, register_unix_socket_meta, remove_unix_socket_meta, ways_of, write_sockaddr_un, Ways,
};

/// Read up to `count` bytes from socket `blob_id` into user `buf_ptr`, consuming only after copy succeeds.
pub fn socket_read_to_user(
    blob_id: BlobId,
    buf_ptr: u64,
    count: usize,
    consume: bool,
    nonblock: bool,
) -> Result<i64, FsBridgeError> {
    if ways_of(&blob_id).is_dgram {
        return dgram_read_to_user(blob_id, buf_ptr, count, consume, nonblock, 0, 0, 0);
    }
    stream_read_to_user(blob_id, buf_ptr, count, consume, nonblock)
}

/// The same for a socket that gives bytes, and no letters ([`ways_of`]).
pub fn stream_read_to_user(blob_id: BlobId, buf_ptr: u64, count: usize, consume: bool, nonblock: bool) -> Result<i64, FsBridgeError> {
    if count == 0 {
        return Ok(0);
    }
    if buf_ptr == 0 {
        return Err(FsBridgeError::Fault);
    }
    let mut patience = Patience::receiving(blob_id);
    if consume {
        crate::syscall::progress::begin();
    }
    loop {
        let gen = io_wait_gen();
        let guard = SOCKET_PAYLOAD_LOCK.lock();
        let (size, peer) = byte_queue::read_to_user(&blob_id, buf_ptr, count, consume)?;
        let is_over = size == 0 && ((peer != BlobId([0u8; 32]) && is_socket_closed(peer)) || ways_of(&blob_id).no_more_in);
        drop(guard);
        if size != 0 {
            if consume && peer != BlobId([0u8; 32]) {
                notify_io_event(Some(peer));
            }
            return Ok(size as i64);
        }
        if is_over {
            return Ok(0);
        }
        if nonblock {
            return Err(FsBridgeError::WouldBlock);
        }
        patience.wait(Some(blob_id), gen)?;
    }
}

/// Write `input` to a connected `AF_UNIX` `SOCK_STREAM` or `SOCK_DGRAM` socket,
/// blocking on `IO_WAIT_HUB` if the target buffer is full and `!nonblock`.
pub fn write_unix_socket_bytes(
    self_blob: BlobId,
    input: &[u8],
    flags: u32,
    nonblock: bool,
    pid: u32,
) -> Result<i64, FsBridgeError> {
    let nosignal = (flags & 0x4000) != 0;
    // What changes after this wakes this one.
    let (gen, ways) = (io_wait_gen(), ways_of(&self_blob));
    if ways.no_more_out {
        if !nosignal {
            let _ = crate::process::signal::delivery::send_signal_to_pid(
                crate::process::core::pid::Pid(pid),
                crate::process::signal::default::Signal::SIGPIPE,
            );
        }
        return Err(FsBridgeError::BrokenPipe);
    }
    let peer = socket_peer_blob(self_blob)?;
    if peer == BlobId([0u8; 32]) {
        return Err(FsBridgeError::NotConnected);
    }
    if ways.is_dgram {
        return dgram_send_to_blob(self_blob, peer, input, nonblock, pid);
    }
    if input.is_empty() {
        return append_socket_payload(peer, &[]);
    }
    stream_write(self_blob, peer, (gen, ways), input, nosignal, nonblock, pid)
}

/// The same once `peer` is known, for a socket that takes bytes. `(gen, ways)`: [`ways_of`] the socket, and [`io_wait_gen`] before it
/// was asked.
pub fn stream_write(
    self_blob: BlobId,
    peer: BlobId,
    (mut gen, mut ways): (u64, Ways),
    input: &[u8],
    nosignal: bool,
    nonblock: bool,
    pid: u32,
) -> Result<i64, FsBridgeError> {
    let mut patience = Patience::sending(self_blob);
    crate::syscall::progress::begin();
    loop {
        if ways.no_more_out {
            if !nosignal {
                let _ = crate::process::signal::delivery::send_signal_to_pid(
                    crate::process::core::pid::Pid(pid),
                    crate::process::signal::default::Signal::SIGPIPE,
                );
            }
            return Err(FsBridgeError::BrokenPipe);
        }
        match append_socket_payload(peer, input) {
            Ok(n) => return Ok(n),
            Err(FsBridgeError::BrokenPipe) => {
                if !nosignal {
                    let _ = crate::process::signal::delivery::send_signal_to_pid(
                        crate::process::core::pid::Pid(pid),
                        crate::process::signal::default::Signal::SIGPIPE,
                    );
                }
                return Err(FsBridgeError::BrokenPipe);
            }
            Err(FsBridgeError::WouldBlock) if !nonblock => {
                patience.wait(Some(self_blob), gen)?;
                (gen, ways) = (io_wait_gen(), ways_of(&self_blob));
            }
            Err(e) => return Err(e),
        }
    }
}

/// `socketpair(AF_UNIX, SOCK_STREAM|SOCK_DGRAM, 0, sv)`.
#[inline]
pub fn fs_socketpair(
    domain: i32,
    ty: i32,
    protocol: i32,
    sv_ptr: u64,
    pid: u32,
) -> Result<i64, FsBridgeError> {
    if !is_fs_ready() {
        return Err(FsBridgeError::NotReady);
    }
    pub const AF_UNIX: i32 = 1;
    pub const SOCK_STREAM: i32 = 1;
    pub const SOCK_DGRAM: i32 = 2;
    let clean_ty = ty & !((O_NONBLOCK | O_CLOEXEC) as i32);
    if domain != AF_UNIX || protocol != 0 || (clean_ty != SOCK_STREAM && clean_ty != SOCK_DGRAM) {
        return Err(FsBridgeError::Invalid);
    }
    if sv_ptr == 0 {
        return Err(FsBridgeError::Fault);
    }

    let a_blob = next_pseudo_blob(PSEUDO_SOCKET_TAG);
    let b_blob = next_pseudo_blob(PSEUDO_SOCKET_TAG);
    let account = account_of_process(pid);
    let (uid, gid) = process_uid_gid(pid);
    let make = |blob, other| {
        register_unix_socket_meta(blob, clean_ty, pid)?;
        note_peer(blob, (pid, uid, gid));
        byte_queue::connect(&blob, other, account)
    };
    let made = make(a_blob, b_blob).and_then(|()| make(b_blob, a_blob));
    made.and_then(|()| open_socketpair(a_blob, b_blob, ty, sv_ptr, pid)).inspect_err(|_| {
        cleanup_closed_blob(a_blob);
        cleanup_closed_blob(b_blob);
    })
}

/// Opens both ends of a new pair. If it fails, no end is left open.
fn open_socketpair(a_blob: BlobId, b_blob: BlobId, ty: i32, sv_ptr: u64, pid: u32) -> Result<i64, FsBridgeError> {
    let obj_flags = open_flags::O_RDWR | ((ty as u32) & O_NONBLOCK);
    let a_fd = OBJECT_TABLE
        .open(a_blob, obj_flags, 0, pid as u64)
        .map_err(exofs_to_bridge_error)?;
    let b_fd = match OBJECT_TABLE.open(b_blob, obj_flags, 0, pid as u64) {
        Ok(fd) => fd,
        Err(err) => {
            let _ = OBJECT_TABLE.close(a_fd);
            return Err(exofs_to_bridge_error(err));
        }
    };
    let mut sv = [a_fd as i32, b_fd as i32];
    let has_fd_table = process_has_fd_table(pid);
    if has_fd_table {
        let fd_flags = fd_table_flags(ty as u32, open_flags::O_RDWR);
        let Some(a_logical) = install_process_fd(pid, a_fd as u64, fd_flags) else {
            let _ = OBJECT_TABLE.close(a_fd);
            let _ = OBJECT_TABLE.close(b_fd);
            return Err(FsBridgeError::NoMemory);
        };
        let Some(b_logical) = install_process_fd(pid, b_fd as u64, fd_flags) else {
            let _ = close_process_fd(pid, a_logical as u32);
            let _ = OBJECT_TABLE.close(a_fd);
            let _ = OBJECT_TABLE.close(b_fd);
            return Err(FsBridgeError::NoMemory);
        };
        sv = [a_logical, b_logical];
    }
    if write_user_typed(sv_ptr, sv).is_err() {
        if has_fd_table {
            let _ = close_process_fd(pid, sv[0] as u32);
            let _ = close_process_fd(pid, sv[1] as u32);
        }
        let _ = OBJECT_TABLE.close(a_fd);
        let _ = OBJECT_TABLE.close(b_fd);
        return Err(FsBridgeError::Fault);
    }
    Ok(0)
}

/// `socket(AF_UNIX, ty, protocol)`.
pub fn fs_unix_socket(domain: i32, ty: i32, protocol: i32, pid: u32) -> Result<i64, FsBridgeError> {
    if !is_fs_ready() {
        return Err(FsBridgeError::NotReady);
    }
    let clean_ty = ty & !((O_NONBLOCK | O_CLOEXEC) as i32);
    if domain != 1 || protocol != 0 || (clean_ty != 1 && clean_ty != 2) {
        return Err(FsBridgeError::Invalid);
    }
    let blob_id = next_pseudo_blob(PSEUDO_SOCKET_TAG);
    register_unix_socket_meta(blob_id, clean_ty, pid)?;
    let made = byte_queue::connect(&blob_id, BlobId([0u8; 32]), account_of_process(pid));
    made.and_then(|()| open_unix_socket(blob_id, ty, pid)).inspect_err(|_| cleanup_closed_blob(blob_id))
}

fn open_unix_socket(blob_id: BlobId, ty: i32, pid: u32) -> Result<i64, FsBridgeError> {
    let obj_flags = open_flags::O_RDWR | ((ty as u32) & O_NONBLOCK);
    let obj_fd = OBJECT_TABLE
        .open(blob_id, obj_flags, 0, pid as u64)
        .map_err(exofs_to_bridge_error)?;
    if process_has_fd_table(pid) {
        let fd_flags = fd_table_flags(ty as u32, open_flags::O_RDWR);
        if let Some(logical) = install_process_fd(pid, obj_fd as u64, fd_flags) {
            return Ok(logical as i64);
        }
        let _ = OBJECT_TABLE.close(obj_fd);
        return Err(FsBridgeError::NoMemory);
    }
    Ok(obj_fd as i64)
}

/// `bind(fd, sockaddr_un*, addrlen)`.
pub fn fs_unix_bind(
    fd: u32,
    addr_ptr: u64,
    addr_len: u64,
    pid: u32,
) -> Result<i64, FsBridgeError> {
    if !is_fs_ready() {
        return Err(FsBridgeError::NotReady);
    }
    let resolved = resolve_fd(pid, fd)?;
    let entry = OBJECT_TABLE
        .get(resolved.handle)
        .map_err(exofs_to_bridge_error)?;
    if !is_pseudo_blob(&entry.blob_id, PSEUDO_SOCKET_TAG) {
        return Err(FsBridgeError::Invalid);
    }
    let mut normalized = parse_sockaddr_un_path(addr_ptr, addr_len)?;
    check_and_scope_abstract_unix_addr(
        pid,
        &mut normalized,
        crate::syscall::numbers::SYS_BIND as u32,
    )?;
    let is_abstract = is_abstract_unix_addr(&normalized);
    let is_dgram = socket_is_dgram(entry.blob_id);

    {
        let meta = UNIX_SOCKET_META.lock();
        if let Some(m) = meta.get(&entry.blob_id) {
            if !m.bound_path.is_empty() {
                return Err(FsBridgeError::Invalid);
            }
        }
    }

    if is_abstract {
        if UNIX_LISTENERS.lock().iter().any(|l| l.path == normalized)
            || UNIX_DGRAM_ENDPOINTS
                .lock()
                .iter()
                .any(|(p, _)| *p == normalized)
        {
            return Err(FsBridgeError::AddrInUse);
        }
    } else {
        let _names = crate::fs::exofs::syscall::blob_names::lock_names();
        let found = find_path(&normalized, false)?;
        if found.entry.is_some() {
            return Err(FsBridgeError::AddrInUse);
        }
        check_name_change(&normalized, &found.folder, None, pid)?;
        let file_blob = allocate_fresh_file_blob(&normalized)?;
        BLOB_CACHE
            .insert_dirty(file_blob, Vec::new())
            .map_err(exofs_to_bridge_error)?;
        set_up_new_file(file_blob, S_IFSOCK | apply_umask(0o777, 0o777, pid), pid, &normalized);
        name_new_blob(&found.folder, found.name(), file_blob, PATH_INDEX_KIND_FILE)?;
    }

    {
        let mut meta = UNIX_SOCKET_META.lock();
        if let Some(m) = meta.get_mut(&entry.blob_id) {
            m.bound_path = normalized.clone();
        }
    }

    if is_dgram {
        let mut eps = UNIX_DGRAM_ENDPOINTS.lock();
        if eps.iter().any(|(p, _)| *p == normalized) {
            return Err(FsBridgeError::AddrInUse);
        }
        eps.try_reserve(1).map_err(|_| FsBridgeError::NoMemory)?;
        eps.push((normalized, entry.blob_id));
    } else {
        let mut listeners = UNIX_LISTENERS.lock();
        if let Some(existing) = listeners.iter_mut().find(|l| l.path == normalized) {
            existing.listener_blob = entry.blob_id;
            existing.pending.clear();
            existing.listening = false;
            existing.backlog = 0;
        } else {
            listeners
                .try_reserve(1)
                .map_err(|_| FsBridgeError::NoMemory)?;
            listeners.push(UnixListenerEntry {
                path: normalized,
                listener_blob: entry.blob_id,
                pending: Vec::new(),
                listening: false,
                backlog: 0,
            });
        }
    }
    Ok(0)
}

/// `listen(fd, backlog)`.
pub fn fs_unix_listen(fd: u32, backlog: i32, pid: u32) -> Result<i64, FsBridgeError> {
    let resolved = resolve_fd(pid, fd)?;
    let entry = OBJECT_TABLE
        .get(resolved.handle)
        .map_err(exofs_to_bridge_error)?;
    if !is_pseudo_blob(&entry.blob_id, PSEUDO_SOCKET_TAG) {
        return Err(FsBridgeError::Invalid);
    }
    if socket_is_dgram(entry.blob_id) {
        return Err(FsBridgeError::OpNotSupp);
    }
    let mut listeners = UNIX_LISTENERS.lock();
    let Some(listener) = listeners
        .iter_mut()
        .find(|l| l.listener_blob == entry.blob_id)
    else {
        return Err(FsBridgeError::Invalid);
    };
    listener.listening = true;
    listener.backlog = (backlog.max(1) as usize).min(128);
    Ok(0)
}

/// `connect(fd, sockaddr_un*, addrlen)`.
pub fn fs_unix_connect(
    fd: u32,
    addr_ptr: u64,
    addr_len: u64,
    pid: u32,
) -> Result<i64, FsBridgeError> {
    if !is_fs_ready() {
        return Err(FsBridgeError::NotReady);
    }
    let resolved = resolve_fd(pid, fd)?;
    let entry = OBJECT_TABLE
        .get(resolved.handle)
        .map_err(exofs_to_bridge_error)?;
    if !is_pseudo_blob(&entry.blob_id, PSEUDO_SOCKET_TAG) {
        return Err(FsBridgeError::Invalid);
    }
    let mut normalized = parse_sockaddr_un_path(addr_ptr, addr_len)?;
    check_and_scope_abstract_unix_addr(
        pid,
        &mut normalized,
        crate::syscall::numbers::SYS_BIND as u32,
    )?;
    let is_abstract = is_abstract_unix_addr(&normalized);
    check_may_talk(&normalized, pid)?;

    if socket_is_dgram(entry.blob_id) {
        let target_blob = {
            let eps = UNIX_DGRAM_ENDPOINTS.lock();
            eps.iter()
                .find(|(p, _)| *p == normalized)
                .map(|(_, b)| *b)
        };
        let Some(target_blob) = target_blob else {
            return Err(if is_abstract || path_entry(&normalized).is_ok() {
                FsBridgeError::ConnRefused
            } else {
                FsBridgeError::NotFound
            });
        };
        let _guard = SOCKET_PAYLOAD_LOCK.lock();
        byte_queue::connect(&entry.blob_id, target_blob, account_of_process(pid))?;
        drop(_guard);
        let mut meta = UNIX_SOCKET_META.lock();
        if let Some(m) = meta.get_mut(&entry.blob_id) {
            m.peer_path = normalized;
            let (uid, gid) = process_uid_gid(pid);
            m.cred_pid = pid;
            m.cred_uid = uid;
            m.cred_gid = gid;
        }
        return Ok(0);
    }

    let server_blob = next_pseudo_blob(PSEUDO_SOCKET_TAG);

    let _guard = SOCKET_PAYLOAD_LOCK.lock();
    if is_socket_closed(entry.blob_id) {
        return Err(FsBridgeError::Invalid);
    }
    if byte_queue::peer(&entry.blob_id)? != BlobId([0u8; 32]) {
        return Err(FsBridgeError::IsConn);
    }

    let mut listeners = UNIX_LISTENERS.lock();
    if listeners.iter().any(|l| l.listener_blob == entry.blob_id) {
        return Err(FsBridgeError::Invalid);
    }
    let Some(listener) = listeners.iter_mut().find(|l| l.path == normalized) else {
        drop(listeners);
        drop(_guard);
        return Err(if is_abstract || path_entry(&normalized).is_ok() {
            FsBridgeError::ConnRefused
        } else {
            FsBridgeError::NotFound
        });
    };
    if !listener.listening {
        return Err(FsBridgeError::ConnRefused);
    }
    if listener.pending.len() >= listener.backlog {
        return Err(FsBridgeError::WouldBlock);
    }
    listener
        .pending
        .try_reserve(1)
        .map_err(|_| FsBridgeError::NoMemory)?;

    // Each queue is counted for the one that writes into it: the caller, and whoever listens.
    let host = UNIX_SOCKET_META.lock().get(&listener.listener_blob).map(|m| m.account);
    let caller = account_of_process(pid);
    // What the caller asked for before there was anybody at the other end.
    let asked = UNIX_SOCKET_META.lock().get(&entry.blob_id).map(|m| (m.sndbuf, m.rcvbuf));
    // The end that nobody has accepted yet is one more of the caller, and not of whoever listens.
    register_unix_socket_meta(server_blob, 1, pid)?;
    let connected = byte_queue::connect(&server_blob, entry.blob_id, caller).and_then(|()| byte_queue::connect(&entry.blob_id, server_blob, host.unwrap_or(caller)));
    connected.inspect_err(|_| {
        byte_queue::remove(&server_blob);
        remove_unix_socket_meta(server_blob);
    })?;
    if let Some((sndbuf, rcvbuf)) = asked {
        byte_queue::set_room(&server_blob, sndbuf as usize);
        byte_queue::set_room(&entry.blob_id, rcvbuf as usize);
    }
    let listener_blob = listener.listener_blob;
    listener.pending.push(server_blob);
    drop(listeners);
    drop(_guard);

    let (client_uid, client_gid) = process_uid_gid(pid);
    let (client_bound_path, server_cred) = {
        let mut meta = UNIX_SOCKET_META.lock();
        let l_cred = meta.get(&listener_blob)
            .map(|m| (m.cred_pid, m.cred_uid, m.cred_gid, m.sock_type))
            .unwrap_or((pid, client_uid, client_gid, 1));
        let mut c_bound = Vec::new();
        if let Some(cm) = meta.get_mut(&entry.blob_id) {
            cm.peer_path = normalized.clone();
            cm.cred_pid = pid;
            cm.cred_uid = client_uid;
            cm.cred_gid = client_gid;
            c_bound = cm.bound_path.clone();
        }
        (c_bound, l_cred)
    };
    {
        let mut meta = UNIX_SOCKET_META.lock();
        if let Some(sm) = meta.get_mut(&server_blob) {
            sm.sock_type = server_cred.3;
            sm.cred_pid = server_cred.0;
            sm.cred_uid = server_cred.1;
            sm.cred_gid = server_cred.2;
            sm.bound_path = normalized;
            sm.peer_path = client_bound_path;
        }
    }
    note_peer(entry.blob_id, (server_cred.0, server_cred.1, server_cred.2));
    note_peer(server_blob, (pid, client_uid, client_gid));
    notify_io_event(Some(listener_blob));
    Ok(0)
}

/// `accept(fd, addr_ptr, addr_len_ptr)`.
pub fn fs_unix_accept(
    fd: u32,
    addr_ptr: u64,
    addr_len_ptr: u64,
    pid: u32,
) -> Result<i64, FsBridgeError> {
    if !is_fs_ready() {
        return Err(FsBridgeError::NotReady);
    }
    let resolved = resolve_fd(pid, fd)?;
    let entry = OBJECT_TABLE
        .get(resolved.handle)
        .map_err(exofs_to_bridge_error)?;
    if !is_pseudo_blob(&entry.blob_id, PSEUDO_SOCKET_TAG) {
        return Err(FsBridgeError::Invalid);
    }
    if socket_is_dgram(entry.blob_id) {
        return Err(FsBridgeError::OpNotSupp);
    }
    let nonblock = ((resolved.flags | entry.flags) & O_NONBLOCK) != 0;
    let mut patience = Patience::receiving(entry.blob_id);
    let server_blob = loop {
        let gen = io_wait_gen();
        {
            let mut listeners = UNIX_LISTENERS.lock();
            let Some(listener) = listeners
                .iter_mut()
                .find(|l| l.listener_blob == entry.blob_id)
            else {
                return Err(FsBridgeError::Invalid);
            };
            if !listener.listening {
                return Err(FsBridgeError::Invalid);
            }
            if !listener.pending.is_empty() {
                break listener.pending.remove(0);
            }
        }
        if nonblock {
            return Err(FsBridgeError::WouldBlock);
        }
        patience.wait(None, gen)?;
    };
    let_in(server_blob, addr_ptr, addr_len_ptr, pid).inspect_err(|_| {
        // Nobody else will ever hold this end: whoever is at the other one learns that now.
        cleanup_closed_blob(server_blob)
    })
}

/// Gives the program the end of a connection that it has accepted, and the name of who called.
fn let_in(server_blob: BlobId, addr_ptr: u64, addr_len_ptr: u64, pid: u32) -> Result<i64, FsBridgeError> {
    if addr_ptr != 0 && addr_len_ptr != 0 {
        let peer_path = UNIX_SOCKET_META
            .lock()
            .get(&server_blob)
            .map(|m| m.peer_path.clone())
            .unwrap_or_default();
        write_sockaddr_un(addr_ptr, addr_len_ptr, &peer_path)?;
    }
    let s_fd = OBJECT_TABLE
        .open(server_blob, open_flags::O_RDWR, 0, pid as u64)
        .map_err(exofs_to_bridge_error)?;
    if process_has_fd_table(pid) {
        let fd_flags = fd_table_flags(0, open_flags::O_RDWR);
        if let Some(logical) = install_process_fd(pid, s_fd as u64, fd_flags) {
            return Ok(logical as i64);
        }
        let _ = close_object_handle_with_cleanup(s_fd);
        return Err(FsBridgeError::NoMemory);
    }
    Ok(s_fd as i64)
}

/// `shutdown(fd, how)` on `AF_UNIX` socket.
pub fn fs_unix_shutdown(fd: u32, how: i32, pid: u32) -> Result<i64, FsBridgeError> {
    if !is_fs_ready() {
        return Err(FsBridgeError::NotReady);
    }
    if !(0..=2).contains(&how) {
        return Err(FsBridgeError::Invalid);
    }
    let resolved = resolve_fd(pid, fd)?;
    let entry = OBJECT_TABLE
        .get(resolved.handle)
        .map_err(exofs_to_bridge_error)?;
    if !is_pseudo_blob(&entry.blob_id, PSEUDO_SOCKET_TAG) {
        return Err(FsBridgeError::Invalid);
    }
    let peer = socket_peer_blob(entry.blob_id)?;
    if peer == BlobId([0u8; 32]) && !socket_is_dgram(entry.blob_id) {
        return Err(FsBridgeError::NotConnected);
    }
    let shut_rd = how == 0 || how == 2;
    let shut_wr = how == 1 || how == 2;
    {
        let mut meta = UNIX_SOCKET_META.lock();
        if let Some(m) = meta.get_mut(&entry.blob_id) {
            if shut_rd {
                m.shutdown_rd = true;
            }
            if shut_wr {
                m.shutdown_wr = true;
            }
        }
        if shut_wr && peer != BlobId([0u8; 32]) {
            if let Some(pm) = meta.get_mut(&peer) {
                pm.peer_shutdown_wr = true;
            }
        }
    }
    notify_io_event(Some(entry.blob_id));
    if peer != BlobId([0u8; 32]) {
        notify_io_event(Some(peer));
    }
    Ok(0)
}

/// `getsockname(fd, addr, addrlen)` on `AF_UNIX` socket.
pub fn fs_unix_getsockname(
    fd: u32,
    addr_ptr: u64,
    addr_len_ptr: u64,
    pid: u32,
) -> Result<i64, FsBridgeError> {
    if !is_fs_ready() {
        return Err(FsBridgeError::NotReady);
    }
    let resolved = resolve_fd(pid, fd)?;
    let entry = OBJECT_TABLE
        .get(resolved.handle)
        .map_err(exofs_to_bridge_error)?;
    if !is_pseudo_blob(&entry.blob_id, PSEUDO_SOCKET_TAG) {
        return Err(FsBridgeError::Invalid);
    }
    let path = UNIX_SOCKET_META
        .lock()
        .get(&entry.blob_id)
        .map(|m| m.bound_path.clone())
        .unwrap_or_default();
    write_sockaddr_un(addr_ptr, addr_len_ptr, &path)?;
    Ok(0)
}

/// `getpeername(fd, addr, addrlen)` on `AF_UNIX` socket.
pub fn fs_unix_getpeername(
    fd: u32,
    addr_ptr: u64,
    addr_len_ptr: u64,
    pid: u32,
) -> Result<i64, FsBridgeError> {
    if !is_fs_ready() {
        return Err(FsBridgeError::NotReady);
    }
    let resolved = resolve_fd(pid, fd)?;
    let entry = OBJECT_TABLE
        .get(resolved.handle)
        .map_err(exofs_to_bridge_error)?;
    if !is_pseudo_blob(&entry.blob_id, PSEUDO_SOCKET_TAG) {
        return Err(FsBridgeError::Invalid);
    }
    let peer = socket_peer_blob(entry.blob_id)?;
    if peer == BlobId([0u8; 32]) {
        return Err(FsBridgeError::NotConnected);
    }
    let path = {
        let meta = UNIX_SOCKET_META.lock();
        meta.get(&peer)
            .map(|m| m.bound_path.clone())
            .or_else(|| {
                meta.get(&entry.blob_id)
                    .map(|m| m.peer_path.clone())
            })
            .unwrap_or_default()
    };
    write_sockaddr_un(addr_ptr, addr_len_ptr, &path)?;
    Ok(0)
}
