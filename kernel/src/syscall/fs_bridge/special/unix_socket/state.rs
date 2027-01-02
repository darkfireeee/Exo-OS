//! # syscall/fs_bridge/special/unix_socket/state.rs — `AF_UNIX` tables, readiness & abstract namespace

use alloc::boxed::Box;
use crate::memory::utils::map::Map;
use alloc::collections::VecDeque;
use alloc::vec::Vec;
use spin::Mutex;

use crate::fs::exofs::core::BlobId;
use crate::fs::exofs::syscall::object_fd::OBJECT_TABLE;
use crate::syscall::fs_bridge::*;
use crate::syscall::validation::{copy_from_user, copy_to_user, read_user_typed, write_user_typed};

use crate::security::shares::{account_of, Account, Asker, Charge, Kind};
use super::dgram::{close_letter, dgram_queue_len, MAX_DGRAM_QUEUE_PACKETS};

pub static SOCKET_PAYLOAD_LOCK: Mutex<()> = Mutex::new(());
pub const SOCKET_MAX_CAPACITY: usize = 131072;

/// A socket that had this number is gone: its queue went with it.
#[inline]
pub fn is_socket_closed(blob_id: BlobId) -> bool {
    blob_id != BlobId([0u8; 32]) && !byte_queue::exists(&blob_id)
}

#[inline]
pub(super) fn is_socket_peer_closed_locked(blob_id: BlobId) -> bool {
    byte_queue::peer(&blob_id).is_ok_and(|peer| peer != BlobId([0u8; 32]) && is_socket_closed(peer))
}

pub struct UnixSocketMeta {
    pub blob_id: BlobId,
    pub sock_type: i32,
    pub bound_path: Vec<u8>,
    pub peer_path: Vec<u8>,
    pub shutdown_rd: bool,
    pub shutdown_wr: bool,
    pub peer_shutdown_wr: bool,
    pub cred_pid: u32,
    pub cred_uid: u32,
    pub cred_gid: u32,
    /// Who was at the other end when they met: process, user, group.
    pub peer: Option<(u32, u32, u32)>,
    pub reuseaddr: bool,
    pub rcvbuf: u32,
    pub sndbuf: u32,
    /// `SO_RCVTIMEO` and `SO_SNDTIMEO`, 0 for no limit.
    pub rcv_timeout_ns: u64,
    pub snd_timeout_ns: u64,
    /// Datagrams that wait here. They go when the socket goes.
    pub letters: VecDeque<UnixDgramPacket>,
    /// The share of its creator, that its letters are counted in.
    pub account: Account,
    pub(super) _place: Charge,
}

impl UnixSocketMeta {
    fn new(blob_id: BlobId, sock_type: i32, pid: u32, place: Charge) -> Self {
        let (uid, gid) = process_uid_gid(pid);
        Self {
            blob_id,
            sock_type,
            bound_path: Vec::new(),
            peer_path: Vec::new(),
            shutdown_rd: false,
            shutdown_wr: false,
            peer_shutdown_wr: false,
            cred_pid: pid,
            cred_uid: uid,
            cred_gid: gid,
            peer: None,
            reuseaddr: false,
            rcvbuf: SOCKET_MAX_CAPACITY as u32,
            sndbuf: SOCKET_MAX_CAPACITY as u32,
            letters: VecDeque::new(),
            account: account_of(uid),
            _place: place,
            rcv_timeout_ns: 0,
            snd_timeout_ns: 0,
        }
    }
}

/// Local sockets, by their number: each byte that programs give each other looks for two of them.
pub struct Sockets(Map<u64, Box<UnixSocketMeta>>);

/// Pipes, sockets and the like all have another one (`pseudo_blob_id`).
fn number_of(blob: &BlobId) -> u64 {
    blob.0[4..12].iter().rev().fold(0, |number, &byte| number << 8 | u64::from(byte))
}

impl Sockets {
    pub fn get(&self, blob: &BlobId) -> Option<&UnixSocketMeta> {
        self.0.get(&number_of(blob)).map(|socket| &**socket).filter(|socket| socket.blob_id == *blob)
    }

    pub fn get_mut(&mut self, blob: &BlobId) -> Option<&mut UnixSocketMeta> {
        self.0.get_mut(&number_of(blob)).map(|socket| &mut **socket).filter(|socket| socket.blob_id == *blob)
    }

    pub fn values(&self) -> impl Iterator<Item = &UnixSocketMeta> {
        self.0.values().map(|socket| &**socket)
    }

    pub(super) fn insert(&mut self, socket: UnixSocketMeta) -> Result<(), FsBridgeError> {
        let number = number_of(&socket.blob_id);
        self.0.insert(number, Box::try_new(socket).map_err(|_| FsBridgeError::NoMemory)?);
        Ok(())
    }

    fn remove(&mut self, blob: &BlobId) -> Option<Box<UnixSocketMeta>> {
        self.get(blob)?;
        self.0.remove(&number_of(blob))
    }
}

pub static UNIX_SOCKET_META: Mutex<Sockets> = Mutex::new(Sockets(Map::new()));

pub(in crate::syscall::fs_bridge) fn process_uid_gid(pid: u32) -> (u32, u32) {
    crate::process::core::registry::PROCESS_REGISTRY
        .find_by_pid(crate::process::core::pid::Pid(pid))
        .map(|pcb| {
            let c = pcb.creds.lock();
            (c.euid, c.egid)
        })
        // Nobody, rather than `root`.
        .unwrap_or(if pid == 0 { (0, 0) } else { (u32::MAX, u32::MAX) })
}

/// Remembers who is at the other end: it may end at any time, and a service still has to know.
pub(super) fn note_peer(blob_id: BlobId, peer: (u32, u32, u32)) {
    if let Some(meta) = UNIX_SOCKET_META.lock().get_mut(&blob_id) {
        meta.peer = Some(peer);
    }
}

/// Refuses to talk to the socket at `path` (without links) to those who may not write to it.
pub(super) fn check_may_talk(path: &[u8], pid: u32) -> Result<(), FsBridgeError> {
    if is_abstract_unix_addr(path) {
        return Ok(());
    }
    let (file, _) = path_entry(path)?;
    check_open(&file, false, true, pid)
}

/// The wait of one call on a socket, that its `SO_RCVTIMEO` or `SO_SNDTIMEO` ends.
pub(super) struct Patience {
    blob_id: BlobId,
    is_sending: bool,
    /// Read when the call first has to wait: not on the way of one that finds what it wants.
    deadline_ns: Option<Option<u64>>,
}

impl Patience {
    pub(super) fn receiving(blob_id: BlobId) -> Self {
        Self { blob_id, is_sending: false, deadline_ns: None }
    }

    pub(super) fn sending(blob_id: BlobId) -> Self {
        Self { blob_id, is_sending: true, deadline_ns: None }
    }

    /// Sleeps until something changes for `wanted`. `WouldBlock` once the time of the socket is up.
    pub(super) fn wait(&mut self, wanted: Option<BlobId>, seen: u64) -> Result<(), FsBridgeError> {
        let (blob_id, is_sending) = (self.blob_id, self.is_sending);
        let deadline = *self.deadline_ns.get_or_insert_with(|| {
            let table = UNIX_SOCKET_META.lock();
            let socket = table.get(&blob_id);
            let limit = socket.map_or(0, |m| if is_sending { m.snd_timeout_ns } else { m.rcv_timeout_ns });
            (limit != 0).then(|| crate::scheduler::timer::clock::monotonic_ns().saturating_add(limit))
        });
        if wait_for_event(wanted, seen, deadline, 1_000_000_000)? { Ok(()) } else { Err(FsBridgeError::WouldBlock) }
    }
}

/// A new socket, that is counted for the user of `pid`. Refused if they have enough of them.
pub(super) fn register_unix_socket_meta(blob_id: BlobId, sock_type: i32, pid: u32) -> Result<(), FsBridgeError> {
    let asker = Asker::of(pid);
    let mut table = UNIX_SOCKET_META.lock();
    let place = asker.place(Kind::LocalSockets, table.0.len()).ok_or(FsBridgeError::NoMemory)?;
    table.insert(UnixSocketMeta::new(blob_id, sock_type, pid, place))
}

/// Forgets the socket, and gives back the letters that nobody will read: their descriptors have to be closed.
pub(super) fn remove_unix_socket_meta(blob_id: BlobId) -> VecDeque<UnixDgramPacket> {
    UNIX_SOCKET_META.lock().remove(&blob_id).map(|socket| socket.letters).unwrap_or_default()
}

#[inline]
pub fn socket_is_read_shutdown(blob_id: BlobId) -> bool {
    UNIX_SOCKET_META
        .lock()
        .get(&blob_id)
        .map(|m| m.shutdown_rd || m.peer_shutdown_wr)
        .unwrap_or(false)
}

/// What a message has to know of its socket.
#[derive(Clone, Copy, Default)]
pub struct Ways {
    pub is_dgram: bool,
    pub no_more_out: bool,
    pub no_more_in: bool,
}

/// All of it at once. For one that is not there: nothing special.
pub fn ways_of(blob_id: &BlobId) -> Ways {
    let sockets = UNIX_SOCKET_META.lock();
    sockets.get(blob_id).map_or(Ways::default(), |m| Ways { is_dgram: m.sock_type == 2, no_more_out: m.shutdown_wr, no_more_in: m.shutdown_rd || m.peer_shutdown_wr })
}

#[inline]
pub fn socket_is_write_shutdown(blob_id: BlobId) -> bool {
    UNIX_SOCKET_META
        .lock()
        .get(&blob_id)
        .map(|m| m.shutdown_wr)
        .unwrap_or(false)
}

pub struct UnixListenerEntry {
    pub path: Vec<u8>,
    pub listener_blob: BlobId,
    pub pending: Vec<BlobId>,
    pub listening: bool,
    pub backlog: usize,
}

pub struct UnixDgramPacket {
    pub sender_path: Vec<u8>,
    pub data: Vec<u8>,
    /// Descriptors that travel with it: `(object handle, flags)`, and who sent them.
    pub fds: Vec<(u32, u32)>,
    pub sender_pid: u32,
    /// The count of its bytes, that ends with it. A copy made to be read has none.
    pub charge: Option<Charge>,
}

pub static UNIX_LISTENERS: Mutex<Vec<UnixListenerEntry>> = Mutex::new(Vec::new());
pub static UNIX_DGRAM_ENDPOINTS: Mutex<Vec<(Vec<u8>, BlobId)>> = Mutex::new(Vec::new());
/// Queued `SCM_RIGHTS` FDs: `(target_socket_blob, dup_obj_handle, fd_flags, sender_pid)`.
pub static SOCKET_ANCILLARY_FDS: Mutex<Vec<(BlobId, u32, u32, u32)>> = Mutex::new(Vec::new());

#[inline]
pub fn socket_is_dgram(blob_id: BlobId) -> bool {
    UNIX_SOCKET_META
        .lock()
        .get(&blob_id)
        .map(|m| m.sock_type == 2)
        .unwrap_or(false)
}

pub fn on_socket_blob_closed(blob_id: BlobId) {
    let mut to_close = Vec::new();
    let _ = to_close.try_reserve(1);
    to_close.push(blob_id);
    {
        let mut listeners = UNIX_LISTENERS.lock();
        let mut i = 0;
        while i < listeners.len() {
            if listeners[i].listener_blob == blob_id {
                let removed = listeners.swap_remove(i);
                for pending in removed.pending {
                    if to_close.try_reserve(1).is_ok() {
                        to_close.push(pending);
                    }
                }
            } else {
                i += 1;
            }
        }
    }
    {
        let mut dgram_eps = UNIX_DGRAM_ENDPOINTS.lock();
        let mut i = 0;
        while i < dgram_eps.len() {
            if dgram_eps[i].1 == blob_id {
                dgram_eps.swap_remove(i);
            } else {
                i += 1;
            }
        }
    }
    let mut ancillary_handles = Vec::new();
    let mut peers_to_wake = Vec::new();
    let mut letters = VecDeque::new();
    {
        let _guard = SOCKET_PAYLOAD_LOCK.lock();
        for &s_blob in &to_close {
            let peer = byte_queue::peer(&s_blob).unwrap_or(BlobId([0u8; 32]));
            byte_queue::remove(&s_blob);
            letters.append(&mut remove_unix_socket_meta(s_blob));

            if peer != BlobId([0u8; 32]) && peers_to_wake.try_reserve(1).is_ok() {
                peers_to_wake.push(peer);
            }

            {
                let mut q = SOCKET_ANCILLARY_FDS.lock();
                let mut i = 0;
                while i < q.len() {
                    if q[i].0 == s_blob {
                        let (_, dup_handle, _, _) = q.remove(i);
                        if ancillary_handles.try_reserve(1).is_ok() {
                            ancillary_handles.push(dup_handle);
                        } else {
                            let _ = OBJECT_TABLE.close(dup_handle);
                        }
                    } else {
                        i += 1;
                    }
                }
            }
        }
    }

    for h in ancillary_handles {
        let maybe_blob = OBJECT_TABLE.get(h).ok().map(|e| e.blob_id);
        if OBJECT_TABLE.close(h) {
            if let Some(b) = maybe_blob {
                cleanup_closed_blob(b);
            }
        }
    }
    letters.into_iter().for_each(close_letter);
    for peer in peers_to_wake {
        notify_io_event(Some(peer));
    }
}

#[inline]
pub fn socket_peer_blob(blob_id: BlobId) -> Result<BlobId, FsBridgeError> {
    byte_queue::peer(&blob_id)
}

#[inline]
pub fn socket_payload_len(blob_id: BlobId) -> usize {
    byte_queue::len(&blob_id)
}

/// The next bytes of a socket, at most `count`. If `consume`, they leave it.
pub fn read_socket_payload(blob_id: BlobId, count: usize, consume: bool) -> Result<Vec<u8>, FsBridgeError> {
    let _guard = SOCKET_PAYLOAD_LOCK.lock();
    byte_queue::read_to_vec(&blob_id, count, consume)
}

pub(super) fn append_socket_payload_locked(blob_id: BlobId, bytes: &[u8]) -> Result<i64, FsBridgeError> {
    if blob_id == BlobId([0u8; 32]) {
        return Err(FsBridgeError::NotConnected);
    }
    match byte_queue::append(&blob_id, bytes, SOCKET_MAX_CAPACITY) {
        // It is closed.
        Err(FsBridgeError::NotFound) => Err(FsBridgeError::BrokenPipe),
        written => written.map(|written| written as i64),
    }
}

#[inline]
pub fn append_socket_payload(blob_id: BlobId, bytes: &[u8]) -> Result<i64, FsBridgeError> {
    let written = {
        let _guard = SOCKET_PAYLOAD_LOCK.lock();
        append_socket_payload_locked(blob_id, bytes)?
    };
    if written > 0 {
        notify_io_event(Some(blob_id));
    }
    Ok(written)
}

#[inline]
pub fn fs_is_unix_socket_fd(fd: u32, pid: u32) -> bool {
    let Ok(resolved) = resolve_fd(pid, fd) else {
        return false;
    };
    if is_tty_handle(resolved.handle) {
        return false;
    }
    let Ok(entry) = OBJECT_TABLE.get(resolved.handle) else {
        return false;
    };
    is_pseudo_blob(&entry.blob_id, PSEUDO_SOCKET_TAG)
}

pub fn socket_readiness_mask(blob_id: BlobId) -> u32 {
    let mut mask = 0u32;

    {
        let listeners = UNIX_LISTENERS.lock();
        if let Some(l) = listeners.iter().find(|l| l.listener_blob == blob_id) {
            if l.listening && !l.pending.is_empty() {
                mask |= EPOLLIN;
            }
            return mask;
        }
    }

    let (sock_type, shut_rd, shut_wr, peer_shut_wr) = {
        let meta = UNIX_SOCKET_META.lock();
        meta.get(&blob_id)
            .map(|m| {
                (
                    m.sock_type,
                    m.shutdown_rd,
                    m.shutdown_wr,
                    m.peer_shutdown_wr,
                )
            })
            .unwrap_or((1, false, false, false))
    };

    if sock_type == 2 {
        if dgram_queue_len(blob_id) > 0 || shut_rd {
            mask |= EPOLLIN;
        }
        if !shut_wr {
            let peer = socket_peer_blob(blob_id).unwrap_or(BlobId([0u8; 32]));
            if peer == BlobId([0u8; 32]) || dgram_queue_len(peer) < MAX_DGRAM_QUEUE_PACKETS {
                mask |= EPOLLOUT;
            }
        }
        if shut_rd && shut_wr {
            mask |= EPOLLHUP;
        }
        return mask;
    }

    let peer = socket_peer_blob(blob_id).unwrap_or(BlobId([0u8; 32]));
    let peer_closed = peer != BlobId([0u8; 32]) && is_socket_closed(peer);
    let has_data = socket_payload_len(blob_id) != 0;
    let has_ancillary = SOCKET_ANCILLARY_FDS
        .lock()
        .iter()
        .any(|(b, _, _, _)| *b == blob_id);

    if has_data || has_ancillary || peer_closed || shut_rd || peer_shut_wr {
        mask |= EPOLLIN;
    }
    if peer_closed || peer_shut_wr {
        mask |= EPOLLRDHUP;
    }
    if peer_closed || (shut_rd && shut_wr) {
        mask |= EPOLLHUP;
    }
    if !shut_wr && peer != BlobId([0u8; 32]) && !peer_closed {
        if byte_queue::has_room(&peer, SOCKET_MAX_CAPACITY) {
            mask |= EPOLLOUT;
        }
    }
    mask
}

pub(super) fn is_abstract_unix_addr(addr: &[u8]) -> bool {
    !addr.is_empty() && addr[0] == 0
}

/// S3: Confinement of Linux abstract `AF_UNIX` namespace (`sun_path[0] == 0`).
pub(super) fn check_and_scope_abstract_unix_addr(
    pid: u32,
    normalized: &mut Vec<u8>,
    syscall_nr: u32,
) -> Result<(), FsBridgeError> {
    if !is_abstract_unix_addr(normalized) {
        return Ok(());
    }
    let restrictions = crate::security::zero_trust::process_restrictions(pid);
    if (restrictions & crate::security::zero_trust::restriction_flags::NO_UNIX_ABSTRACT) != 0 {
        crate::security::shield_feed::push_event(
            pid,
            crate::security::shield_feed::event_type::SYSCALL,
            crate::security::shield_feed::severity::MEDIUM,
            syscall_nr,
            restrictions,
            0xAB57_8AC7,
        );
        return Err(FsBridgeError::PermDenied);
    }
    Ok(())
}

pub(super) fn parse_sockaddr_un_path(
    addr_ptr: u64,
    addr_len: u64,
) -> Result<Vec<u8>, FsBridgeError> {
    if addr_ptr == 0 || addr_len < 3 {
        return Err(FsBridgeError::Invalid);
    }
    let copy_len = (addr_len as usize).min(110);
    let mut raw = [0u8; 110];
    copy_from_user(raw.as_mut_ptr(), addr_ptr as *const u8, copy_len)
        .map_err(|_| FsBridgeError::Fault)?;
    let family = u16::from_ne_bytes([raw[0], raw[1]]);
    if family != 1 {
        return Err(FsBridgeError::Invalid);
    }
    let path_slice = &raw[2..copy_len];
    if path_slice.is_empty() {
        return Err(FsBridgeError::Invalid);
    }
    if path_slice[0] == 0 {
        if path_slice.len() < 2 {
            return Err(FsBridgeError::Invalid);
        }
        let mut out = Vec::new();
        out.try_reserve_exact(path_slice.len())
            .map_err(|_| FsBridgeError::NoMemory)?;
        out.extend_from_slice(path_slice);
        return Ok(out);
    }
    let end = path_slice
        .iter()
        .position(|&b| b == 0)
        .unwrap_or(path_slice.len());
    if end == 0 {
        return Err(FsBridgeError::Invalid);
    }
    resolve_path_with_symlinks(&path_slice[..end], false, true)
}

pub(super) fn write_sockaddr_un(
    addr_ptr: u64,
    addr_len_ptr: u64,
    path: &[u8],
) -> Result<(), FsBridgeError> {
    if addr_len_ptr == 0 {
        return if addr_ptr == 0 {
            Ok(())
        } else {
            Err(FsBridgeError::Fault)
        };
    }
    let user_cap =
        read_user_typed::<u32>(addr_len_ptr).map_err(|_| FsBridgeError::Fault)? as usize;
    let mut raw = [0u8; 110];
    raw[0..2].copy_from_slice(&1u16.to_ne_bytes());
    let full_len = if path.is_empty() {
        2usize
    } else if path[0] == 0 {
        let copy_n = path.len().min(108);
        raw[2..2 + copy_n].copy_from_slice(&path[..copy_n]);
        2 + copy_n
    } else {
        let copy_n = path.len().min(107);
        raw[2..2 + copy_n].copy_from_slice(&path[..copy_n]);
        raw[2 + copy_n] = 0;
        2 + copy_n + 1
    };
    if addr_ptr != 0 && user_cap > 0 {
        let to_copy = full_len.min(user_cap);
        copy_to_user(addr_ptr as *mut u8, raw.as_ptr(), to_copy)
            .map_err(|_| FsBridgeError::Fault)?;
    }
    write_user_typed::<u32>(addr_len_ptr, full_len as u32).map_err(|_| FsBridgeError::Fault)?;
    Ok(())
}
