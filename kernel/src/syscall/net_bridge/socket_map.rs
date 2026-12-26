//! # syscall/net_bridge/socket_map.rs — Unified `OBJECT_TABLE` / `pcb.files` socket mapping

use alloc::vec::Vec;
use spin::Mutex;

use crate::fs::exofs::core::BlobId;
use crate::fs::exofs::syscall::object_fd::{open_flags, OBJECT_TABLE};
use crate::process::core::pid::Pid;
use crate::security::{service_class_of, ServiceClass};
use crate::syscall::fs_bridge;
use crate::syscall::validation::copy_from_user;
use exo_abi::errno::{EBADF, ECONNRESET, EFAULT, EINVAL, ENOMEM, ENOTSOCK, EPERM};
use exo_abi::numbers::NET_READY_MAX;

use super::{
    dispatch_for, reply_u32, NetReply, NET_HANDLE_TAG, NET_HANDLE_TAG_MASK, NET_OP_CLOSE, NET_OP_POLL,
    SOCK_STREAM,
};

#[derive(Clone, Copy)]
pub(super) struct NetSocketMeta {
    pub(super) blob_id: BlobId,
    net_handle: u32,
    server_run: u32,
    pub(super) link: Option<usize>,
    pub(super) owner_pid: u32,
    pub(super) sock_type: i32,
    pub(super) is_v6: bool,
    pub(super) rcv_timeout_ns: u64,
    pub(super) snd_timeout_ns: u64,
}

pub(super) static NET_SOCKET_MAP: Mutex<Vec<NetSocketMeta>> = Mutex::new(Vec::new());

#[derive(Clone, Copy)]
pub(super) struct ResolvedNetSocket {
    pub(super) blob_id: Option<BlobId>,
    net_handle: u32,
    server_run: u32,
    /// How its bytes go, once it is connected: see `link.rs`.
    pub(super) link: Option<usize>,
    pub(super) owner_pid: u32,
    pub(super) nonblock: bool,
    pub(super) sock_type: i32,
    pub(super) is_v6: bool,
    pub(super) rcv_timeout_ns: u64,
    pub(super) snd_timeout_ns: u64,
}

/// Another `network_server` may have given this number to another connection.
fn current_handle(net_handle: u32, server_run: u32) -> Result<u32, i64> {
    if server_run == super::server_run() {
        Ok(net_handle)
    } else {
        Err(ECONNRESET)
    }
}

impl NetSocketMeta {
    pub(super) fn new(blob_id: BlobId, net_handle: u32, server_run: u32, owner_pid: u32, sock_type: i32, is_v6: bool) -> Self {
        Self { blob_id, net_handle, server_run, link: None, owner_pid, sock_type, is_v6, rcv_timeout_ns: 0, snd_timeout_ns: 0 }
    }

    /// Its number in the `network_server` that runs, or `ECONNRESET` if that one does not know it.
    fn handle(&self) -> Result<u32, i64> {
        current_handle(self.net_handle, self.server_run)
    }

    pub(super) fn resolved(&self, nonblock: bool) -> ResolvedNetSocket {
        ResolvedNetSocket {
            blob_id: Some(self.blob_id),
            net_handle: self.net_handle,
            server_run: self.server_run,
            link: self.link,
            owner_pid: self.owner_pid,
            nonblock,
            sock_type: self.sock_type,
            is_v6: self.is_v6,
            rcv_timeout_ns: self.rcv_timeout_ns,
            snd_timeout_ns: self.snd_timeout_ns,
        }
    }
}

impl ResolvedNetSocket {
    /// Its number in the `network_server` that runs, or `ECONNRESET` if that one does not know it.
    /// To be asked before each call: the server can start again while this program waits.
    pub(super) fn handle(&self) -> Result<u32, i64> {
        current_handle(self.net_handle, self.server_run)
    }

    pub(super) const fn server_run(&self) -> u32 {
        self.server_run
    }

    /// Takes the link that an answer of the server gives. `true` if it was not known.
    pub(super) fn learn_link(&mut self, reply: &NetReply) -> bool {
        let Some(link) = reply.link().filter(|&link| self.link != Some(link)) else {
            return false;
        };
        self.link = Some(link);
        if let Some(meta) = NET_SOCKET_MAP.lock().iter_mut().find(|meta| Some(meta.blob_id) == self.blob_id) {
            meta.link = self.link;
        }
        true
    }
}

/// `server_run` is the one from before the server gave `net_handle`.
pub(super) fn install_net_socket_fd(
    net_handle: u32,
    server_run: u32,
    owner_pid: u32,
    sock_type: i32,
    is_v6: bool,
    open_flags_raw: u32,
) -> Result<i64, i64> {
    if !fs_bridge::is_fs_ready() {
        return Ok(net_handle as i64);
    }
    let blob_id = fs_bridge::next_pseudo_blob(fs_bridge::PSEUDO_NET_SOCKET_TAG);
    if fs_bridge::ensure_blob_exists(blob_id).is_err() {
        let _ = dispatch_for(owner_pid, NET_OP_CLOSE, net_handle, 0, 0, 0, 0);
        return Err(ENOMEM);
    }
    let obj_flags = open_flags::O_RDWR | (open_flags_raw & fs_bridge::O_NONBLOCK);
    let obj_fd = match OBJECT_TABLE.open(blob_id, obj_flags, 0, 0, owner_pid as u64) {
        Ok(fd) => fd,
        Err(_) => {
            let _ = dispatch_for(owner_pid, NET_OP_CLOSE, net_handle, 0, 0, 0, 0);
            return Err(ENOMEM);
        }
    };
    {
        let mut map = NET_SOCKET_MAP.lock();
        if map.try_reserve(1).is_err() {
            drop(map);
            let _ = OBJECT_TABLE.close(obj_fd);
            let _ = dispatch_for(owner_pid, NET_OP_CLOSE, net_handle, 0, 0, 0, 0);
            return Err(ENOMEM);
        }
        map.push(NetSocketMeta::new(blob_id, net_handle, server_run, owner_pid, sock_type, is_v6));
    }
    if fs_bridge::process_has_fd_table(owner_pid) {
        let fd_flags = fs_bridge::fd_table_flags(open_flags_raw, open_flags::O_RDWR);
        if let Some(logical_fd) = fs_bridge::install_process_fd(owner_pid, obj_fd as u64, fd_flags)
        {
            return Ok(logical_fd as i64);
        }
        let _ = fs_bridge::close_object_handle_with_cleanup(obj_fd);
        return Err(ENOMEM);
    }
    Ok(obj_fd as i64)
}

pub(super) fn lookup_net_meta_by_blob(blob_id: BlobId) -> Option<NetSocketMeta> {
    NET_SOCKET_MAP
        .lock()
        .iter()
        .find(|m| m.blob_id == blob_id)
        .copied()
}

pub(super) fn resolve_net_fd(fd: i32, pid: u32) -> Result<ResolvedNetSocket, i64> {
    if fd < 0 {
        return Err(EBADF);
    }
    if fs_bridge::is_fs_ready() {
        if let Ok(res) = fs_bridge::resolve_fd(pid, fd as u32) {
            if !fs_bridge::is_tty_handle(res.handle) {
                if let Ok(entry) = OBJECT_TABLE.get(res.handle) {
                    if fs_bridge::is_pseudo_blob(&entry.blob_id, fs_bridge::PSEUDO_NET_SOCKET_TAG) {
                        let meta = lookup_net_meta_by_blob(entry.blob_id).ok_or(EBADF)?;
                        let nonblock = ((res.flags | entry.flags) & fs_bridge::O_NONBLOCK) != 0;
                        return Ok(meta.resolved(nonblock));
                    }
                    return Err(ENOTSOCK);
                }
            }
            return Err(ENOTSOCK);
        }
    }
    if let Some(raw_handle) = socket_handle_from_raw(fd as u64) {
        return Ok(ResolvedNetSocket {
            blob_id: None,
            net_handle: raw_handle as u32,
            server_run: super::server_run(),
            link: None,
            owner_pid: pid,
            nonblock: false,
            sock_type: SOCK_STREAM,
            is_v6: false,
            rcv_timeout_ns: 0,
            snd_timeout_ns: 0,
        });
    }
    Err(EBADF)
}

pub fn socket_handle_from_raw(raw: u64) -> Option<i32> {
    if raw > i32::MAX as u64 {
        return None;
    }
    let fd = raw as u32;
    (fd & NET_HANDLE_TAG_MASK == NET_HANDLE_TAG).then_some(fd as i32)
}

/// Called by `fs_bridge::cleanup_closed_blob` when the final `OBJECT_TABLE` reference
/// to a `PSEUDO_NET_SOCKET_TAG` blob is closed.
pub fn on_net_socket_blob_closed(blob_id: BlobId) {
    let removed = {
        let mut map = NET_SOCKET_MAP.lock();
        map.iter()
            .position(|m| m.blob_id == blob_id)
            .map(|pos| map.swap_remove(pos))
    };
    if let Some((owner_pid, Ok(handle))) = removed.map(|meta| (meta.owner_pid, meta.handle())) {
        let _ = dispatch_for(owner_pid, NET_OP_CLOSE, handle, 0, 0, 0, 0);
    }
    fs_bridge::notify_io_event(Some(blob_id));
}

/// `network_server` has something new for these sockets: whoever waits for them asks again.
pub fn sockets_ready(handles: u64, count: u64) -> Result<(), i64> {
    if service_class_of(Pid(super::current_pid())) != ServiceClass::NetworkServer {
        return Err(EPERM);
    }
    let mut taken = [0u32; NET_READY_MAX];
    let taken = usize::try_from(count).ok().and_then(|count| taken.get_mut(..count)).ok_or(EINVAL)?;
    copy_from_user(taken.as_mut_ptr().cast(), handles as *const u8, core::mem::size_of_val(taken)).map_err(|_| EFAULT)?;
    let run = super::server_run();
    for &mut handle in taken {
        let of_this_one = |meta: &&NetSocketMeta| meta.net_handle == handle && meta.server_run == run;
        let blob_id = NET_SOCKET_MAP.lock().iter().find(of_this_one).map(|meta| meta.blob_id);
        if blob_id.is_some() {
            fs_bridge::notify_io_event(blob_id);
        }
    }
    Ok(())
}

/// What `poll` says, and how many bytes can be read.
fn poll(sock: &mut ResolvedNetSocket) -> Result<(u32, usize), i64> {
    if let Some(answer) = super::link::poll(sock) {
        return Ok(answer);
    }
    let reply = dispatch_for(sock.owner_pid, NET_OP_POLL, sock.handle()?, 0, 0, 0, 0)?;
    sock.learn_link(&reply);
    // From now on, only the link says when something comes.
    Ok(super::link::poll(sock).unwrap_or((reply_u32(&reply, 0), reply_u32(&reply, 4) as usize)))
}

/// Returns real Linux `poll`/`epoll` readiness bitmask from `network_server`.
pub fn net_poll_mask_for_blob(blob_id: BlobId) -> u32 {
    let Some(meta) = lookup_net_meta_by_blob(blob_id) else {
        return fs_bridge::EPOLLHUP;
    };
    match poll(&mut meta.resolved(false)) {
        Ok((mask, _)) => mask,
        Err(ECONNRESET) => {
            // Reading and writing say so at once.
            fs_bridge::EPOLLERR | fs_bridge::EPOLLHUP | fs_bridge::EPOLLIN | fs_bridge::EPOLLOUT
        }
        Err(_) => fs_bridge::EPOLLERR | fs_bridge::EPOLLHUP,
    }
}

/// Returns available RX byte count for `ioctl(FIONREAD)`.
pub fn net_available_bytes_for_blob(blob_id: BlobId) -> usize {
    let Some(meta) = lookup_net_meta_by_blob(blob_id) else {
        return 0;
    };
    poll(&mut meta.resolved(false)).map_or(0, |(_, waiting)| waiting)
}

/// Whether a process reads its orders from the network and answers there: its descriptors 0 and 1 are connections.
pub fn has_the_network_as_a_terminal(pid: u32) -> bool {
    [0, 1].into_iter().all(|fd| {
        fs_bridge::resolve_fd(pid, fd)
            .ok()
            .filter(|found| !fs_bridge::is_tty_handle(found.handle))
            .and_then(|found| OBJECT_TABLE.get(found.handle).ok())
            .is_some_and(|entry| fs_bridge::is_pseudo_blob(&entry.blob_id, fs_bridge::PSEUDO_NET_SOCKET_TAG))
    })
}
