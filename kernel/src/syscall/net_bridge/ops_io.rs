//! # syscall/net_bridge/ops_io.rs — BSD socket data path (`sendto`, `recvfrom`, `sendmsg`, `recvmsg`, `sockopt`)

use crate::fs::exofs::core::BlobId;
use crate::process::core::pid::Pid;
use crate::syscall::errno::EMSGSIZE;
use crate::syscall::fs_bridge;
use crate::syscall::server_window::ServerWindow;
use crate::syscall::validation::{copy_from_user, copy_to_user, read_user_typed, write_user_typed};
use alloc::vec::Vec;
use exo_abi::errno::{EAGAIN, EBADF, EFAULT, EINVAL, ENETDOWN, ENOMEM, EPIPE};

use super::link::{self, Moved};
use super::data_window::{ensure_net_data_window, lock_net_data_window, or_forget};
use super::socket_map::{lookup_net_meta_by_blob, resolve_net_fd, ResolvedNetSocket, NET_SOCKET_MAP};
use super::{
    call_network, call_network_raw, check_net_permission, current_pid, dispatch_for, make_msg_for, reply_u32, sockaddr,
    wait_net, NetMsg, NetReply, IOV_MAX, MSG_DONTWAIT, MSG_NOSIGNAL, MSG_PEEK, NET_FLAG_USE_DATA_WINDOW,
    NET_INLINE_DATA_MAX, NET_OP_GETSOCKOPT, NET_OP_RECVFROM, NET_OP_SENDTO, NET_OP_SETSOCKOPT, NET_REPLY_DATA_OFFSET,
    SOCK_STREAM, SOL_SOCKET, SO_RCVTIMEO, SO_SNDTIMEO,
};
use exo_wire::Ip;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct LinuxIovec {
    iov_base: u64,
    iov_len: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct LinuxMsghdr {
    msg_name: u64,
    msg_namelen: u32,
    _pad0: u32,
    msg_iov: u64,
    msg_iovlen: u64,
    msg_control: u64,
    msg_controllen: u64,
    msg_flags: i32,
    _pad1: u32,
}

const _: () = assert!(core::mem::size_of::<LinuxMsghdr>() == 56);

/// Pieces of the memory of a program, one after the other.
type Parts<'a> = &'a [(u64, usize)];

fn total(parts: Parts) -> usize {
    parts.iter().map(|&(_, size)| size).sum()
}

/// The pieces that a message names. Their sum is never too large for a number.
fn read_parts(msg: &LinuxMsghdr) -> Result<Vec<(u64, usize)>, i64> {
    if msg.msg_iovlen > IOV_MAX {
        return Err(EMSGSIZE);
    }
    let (mut parts, mut sum) = (Vec::new(), 0usize);
    parts.try_reserve_exact(msg.msg_iovlen as usize).map_err(|_| ENOMEM)?;
    for i in 0..msg.msg_iovlen {
        let at = msg.msg_iov.checked_add(i * core::mem::size_of::<LinuxIovec>() as u64).filter(|_| msg.msg_iov != 0);
        let iov = read_user_typed::<LinuxIovec>(at.ok_or(EFAULT)?).map_err(|_| EFAULT)?;
        let size = iov.iov_len as usize;
        sum = sum.checked_add(size).filter(|&sum| sum <= isize::MAX as usize).ok_or(EINVAL)?;
        if size != 0 {
            if iov.iov_base == 0 {
                return Err(EFAULT);
            }
            parts.push((iov.iov_base, size));
        }
    }
    Ok(parts)
}

fn deadline_after(timeout_ns: u64) -> Option<u64> {
    (timeout_ns != 0).then(|| crate::scheduler::timer::clock::monotonic_ns().saturating_add(timeout_ns))
}

pub fn net_sendto_blob(
    blob_id: BlobId,
    buf_ptr: u64,
    len: usize,
    flags: u32,
    addr_ptr: u64,
    addr_len: u64,
) -> Result<i64, i64> {
    let meta = lookup_net_meta_by_blob(blob_id).ok_or(EBADF)?;
    let sock = meta.resolved((flags & MSG_DONTWAIT) != 0);
    send(sock, &[(buf_ptr, len)], flags, addr_ptr, addr_len)
}

pub fn net_recvfrom_blob(
    blob_id: BlobId,
    buf_ptr: u64,
    len: usize,
    flags: u32,
    addr_ptr: u64,
    addr_len_ptr: u64,
) -> Result<i64, i64> {
    let meta = lookup_net_meta_by_blob(blob_id).ok_or(EBADF)?;
    let sock = meta.resolved((flags & MSG_DONTWAIT) != 0);
    receive_with_address(sock, buf_ptr, len, flags, addr_ptr, addr_len_ptr)
}

/// `readv` and `writev` of a socket whose packets must stay whole: all the pieces make one. `None` for
/// anything else.
pub fn net_vectored(fd: u32, iov_ptr: u64, count: u32, pid: u32, writes: bool) -> Option<Result<i64, i64>> {
    let sock = resolve_net_fd(fd as i32, pid).ok().filter(|sock| sock.sock_type != SOCK_STREAM)?;
    let msg = LinuxMsghdr { msg_iov: iov_ptr, msg_iovlen: count.into(), ..LinuxMsghdr::default() };
    Some(read_parts(&msg).and_then(|parts| match writes {
        true => send(sock, &parts, 0, 0, 0),
        false => receive(&sock, &parts, 0).map(|(size, _)| size as i64),
    }))
}

pub fn net_sendto(
    fd: i32,
    buf_ptr: u64,
    len: usize,
    flags: u32,
    addr_ptr: u64,
    addr_len: u64,
) -> Result<i64, i64> {
    if fd < 0 {
        return Err(EBADF);
    }
    let pid = current_pid();
    if fs_bridge::fs_is_unix_socket_fd(fd as u32, pid) {
        return fs_bridge::fs_unix_sendto(fd as u32, buf_ptr, len, flags, addr_ptr, addr_len, pid)
            .map_err(|e| e.to_errno());
    }
    check_net_permission(crate::syscall::numbers::SYS_SENDTO)?;
    let sock = resolve_net_fd(fd, pid)?;
    send(sock, &[(buf_ptr, len)], flags, addr_ptr, addr_len)
}

fn send(sock: ResolvedNetSocket, parts: Parts, flags: u32, addr_ptr: u64, addr_len: u64) -> Result<i64, i64> {
    if total(parts) == 0 {
        return Ok(0);
    }
    if parts.iter().any(|&(at, size)| at == 0 && size != 0) {
        return Err(EFAULT);
    }
    let to = match addr_ptr {
        0 => (Ip::ANY, 0),
        _ => match sockaddr::read(addr_ptr, addr_len, sock.is_v6)? {
            // As Linux does: nobody in particular is this machine.
            (Ip::ANY, port) => (Ip::LOOPBACK_V6, port),
            (Ip::ANY_V4, port) => (Ip::LOOPBACK_V4, port),
            to => to,
        },
    };
    if sock.sock_type != SOCK_STREAM {
        let sent = send_datagram(&sock, parts, flags, to)?;
        crate::security::activity::sent(current_pid(), sent as usize, true);
        return Ok(sent);
    }
    let mut done = 0;
    for &(at, size) in parts {
        match send_stream(&sock, at, size, if done == 0 { flags } else { flags | MSG_DONTWAIT }, to) {
            Ok(sent) => {
                done += sent;
                if sent < size {
                    break;
                }
            }
            Err(_) if done != 0 => break,
            Err(errno) => return Err(errno),
        }
    }
    crate::security::activity::sent(current_pid(), done, false);
    Ok(done as i64)
}

/// All the pieces in one packet, or nothing.
fn send_datagram(sock: &ResolvedNetSocket, parts: Parts, flags: u32, (addr, port): (Ip, u16)) -> Result<i64, i64> {
    let size = total(parts);
    let nonblock = sock.nonblock || (flags & MSG_DONTWAIT) != 0;
    let deadline = deadline_after(sock.snd_timeout_ns);
    loop {
        let seen = fs_bridge::io_wait_gen();
        let window = ensure_net_data_window().ok_or(ENETDOWN)?;
        if size > window.size() {
            return Err(EMSGSIZE);
        }
        let status = {
            let _lock = lock_net_data_window()?;
            let mut at = 0;
            for &(from, size) in parts {
                or_forget(window.write_from_user(at, from, size))?;
                at += size;
            }
            let flags = flags | NET_FLAG_USE_DATA_WINDOW;
            let msg = make_msg_for(sock.owner_pid, NET_OP_SENDTO, sock.handle()?, size as u64, 0, port.into(), flags);
            call_network(&NetMsg { addr, ..msg })?.status
        };
        match status {
            EAGAIN if !nonblock && wait_net(sock, seen, deadline)? => {}
            status if status < 0 => return Err(status),
            sent => {
                fs_bridge::notify_io_event(sock.blob_id);
                return Ok(sent);
            }
        }
    }
}

fn send_stream(sock: &ResolvedNetSocket, buf_ptr: u64, len: usize, flags: u32, to: (Ip, u16)) -> Result<usize, i64> {
    let mut sock = *sock;
    let nonblock = sock.nonblock || (flags & MSG_DONTWAIT) != 0;
    let deadline = deadline_after(sock.snd_timeout_ns);
    let mut done = 0;
    while done < len {
        let seen = fs_bridge::io_wait_gen();
        let from = buf_ptr.checked_add(done as u64).ok_or(EFAULT);
        let answer = match from.and_then(|from| link::write(&sock, from, len - done, !nonblock)) {
            Ok(Moved::Some(size)) => {
                done += size;
                continue;
            }
            Ok(Moved::Nothing) => Ok(Some(EAGAIN)),
            Ok(Moved::Ask) => from.and_then(|from| {
                let window = ensure_net_data_window();
                let size = (len - done).min(window.as_ref().map_or(NET_INLINE_DATA_MAX, ServerWindow::size));
                let reply = send_chunk(&sock, window.as_ref(), from, size, flags, to)?;
                // `None`: now that the link is known, the bytes go by it.
                Ok(Some(reply.status).filter(|_| !(sock.learn_link(&reply) && reply.status == EAGAIN)))
            }),
            Err(errno) => Err(errno),
        };
        match answer {
            Ok(None) => {}
            // As everywhere: a program that may wait does so until everything has left, unless something stops it.
            Ok(Some(EAGAIN)) if !nonblock => match wait_net(&sock, seen, deadline) {
                Ok(true) => {}
                Ok(false) if done == 0 => return Err(EAGAIN),
                Err(errno) if done == 0 => return Err(errno),
                _ => break,
            },
            Ok(Some(EPIPE)) if done == 0 => {
                if flags & MSG_NOSIGNAL == 0 {
                    use crate::process::signal::{default::Signal, delivery::send_signal_to_pid};
                    crate::arch::x86_64::smp::kernel_lock::be_alone();
                    // The error says it as well, to those that do not listen to signals.
                    let _has_signal = send_signal_to_pid(Pid(current_pid()), Signal::SIGPIPE).is_ok();
                }
                return Err(EPIPE);
            }
            Ok(Some(sent)) if sent > 0 => done += (sent as usize).min(len - done),
            Ok(Some(errno)) | Err(errno) if done == 0 => return Err(errno),
            _ => break,
        }
    }
    Ok(done)
}

/// The answer of the server: what it took, or an error.
fn send_chunk(
    sock: &ResolvedNetSocket,
    window: Option<&ServerWindow>,
    from: u64,
    size: usize,
    flags: u32,
    (addr, port): (Ip, u16),
) -> Result<NetReply, i64> {
    let flags = flags & !NET_FLAG_USE_DATA_WINDOW;
    if let Some(window) = window.filter(|_| size > NET_INLINE_DATA_MAX) {
        let _lock = lock_net_data_window()?;
        or_forget(window.write_from_user(0, from, size))?;
        let flags = flags | NET_FLAG_USE_DATA_WINDOW;
        let msg = make_msg_for(sock.owner_pid, NET_OP_SENDTO, sock.handle()?, size as u64, 0, port.into(), flags);
        return call_network(&NetMsg { addr, ..msg });
    }
    let mut data = [0u8; NET_INLINE_DATA_MAX];
    copy_from_user(data.as_mut_ptr(), from as *const u8, size).map_err(|_| EFAULT)?;
    let msg = make_msg_for(sock.owner_pid, NET_OP_SENDTO, sock.handle()?, size as u64, 0, port.into(), flags);
    let mut reply_raw = [0u8; core::mem::size_of::<NetReply>() + NET_INLINE_DATA_MAX];
    call_network_raw(&NetMsg { addr, ..msg }, &data[..size], &mut reply_raw)?;
    // SAFETY: `call_network_raw` succeeds with a whole `NetReply`, and any value of its bytes is good.
    Ok(unsafe { core::ptr::read_unaligned(reply_raw.as_ptr() as *const NetReply) })
}

pub fn net_recvfrom(
    fd: i32,
    buf_ptr: u64,
    len: usize,
    flags: u32,
    addr_ptr: u64,
    addr_len_ptr: u64,
) -> Result<i64, i64> {
    if fd < 0 {
        return Err(EBADF);
    }
    let pid = current_pid();
    if fs_bridge::fs_is_unix_socket_fd(fd as u32, pid) {
        return fs_bridge::fs_unix_recvfrom(
            fd as u32,
            buf_ptr,
            len,
            flags,
            addr_ptr,
            addr_len_ptr,
            pid,
        )
        .map_err(|e| e.to_errno());
    }
    check_net_permission(crate::syscall::numbers::SYS_RECVFROM)?;
    let sock = resolve_net_fd(fd, pid)?;
    receive_with_address(sock, buf_ptr, len, flags, addr_ptr, addr_len_ptr)
}

fn receive_with_address(
    sock: ResolvedNetSocket,
    buf_ptr: u64,
    len: usize,
    flags: u32,
    addr_ptr: u64,
    addr_len_ptr: u64,
) -> Result<i64, i64> {
    let (size, from) = receive(&sock, &[(buf_ptr, len)], flags)?;
    match from {
        Some(from) => sockaddr::give_with_size(addr_ptr, addr_len_ptr, sock.is_v6, from)?,
        // As Linux does for a connection: its other end has no address here.
        None if addr_ptr != 0 && addr_len_ptr != 0 => write_user_typed(addr_len_ptr, 0u32).map_err(|_| EFAULT)?,
        None => {}
    }
    Ok(size as i64)
}

/// How much was received, and from whom.
fn receive(sock: &ResolvedNetSocket, parts: Parts, flags: u32) -> Result<(usize, Option<(Ip, u16)>), i64> {
    if total(parts) == 0 {
        return Ok((0, None));
    }
    if parts.iter().any(|&(at, size)| at == 0 && size != 0) {
        return Err(EFAULT);
    }
    if sock.sock_type != SOCK_STREAM {
        return receive_datagram(sock, parts, flags).map(|(size, from)| (size, Some(from)));
    }
    let (mut done, mut from) = (0, None);
    for &(at, size) in parts {
        match receive_stream(sock, at, size, if done == 0 { flags } else { flags | MSG_DONTWAIT }) {
            Ok((got, peer)) => {
                from = from.or(peer);
                done += got;
                if got < size || flags & MSG_PEEK != 0 {
                    break;
                }
            }
            Err(_) if done != 0 => break,
            Err(errno) => return Err(errno),
        }
    }
    Ok((done, from))
}

/// One packet. What does not fit in the pieces is lost, as everywhere.
fn receive_datagram(sock: &ResolvedNetSocket, parts: Parts, flags: u32) -> Result<(usize, (Ip, u16)), i64> {
    let nonblock = sock.nonblock || (flags & MSG_DONTWAIT) != 0;
    let deadline = deadline_after(sock.rcv_timeout_ns);
    loop {
        let seen = fs_bridge::io_wait_gen();
        let window = ensure_net_data_window().ok_or(ENETDOWN)?;
        let reply = {
            let _lock = lock_net_data_window()?;
            let (size, flags) = (total(parts).min(window.size()), flags | NET_FLAG_USE_DATA_WINDOW);
            let msg = make_msg_for(sock.owner_pid, NET_OP_RECVFROM, sock.handle()?, size as u64, 0, flags, 0);
            let reply = call_network(&msg)?;
            let (mut at, end) = (0, usize::try_from(reply.status).unwrap_or(0).min(size));
            for &(to, room) in parts {
                let part = room.min(end - at);
                or_forget(window.read_to_user(at, to, part))?;
                at += part;
            }
            reply
        };
        match reply.status {
            EAGAIN if !nonblock && wait_net(sock, seen, deadline)? => {}
            status if status < 0 => return Err(status),
            status => {
                fs_bridge::notify_io_event(sock.blob_id);
                return Ok(((status as usize).min(total(parts)), reply.endpoint()));
            }
        }
    }
}

fn receive_stream(sock: &ResolvedNetSocket, buf_ptr: u64, len: usize, flags: u32) -> Result<(usize, Option<(Ip, u16)>), i64> {
    let mut sock = *sock;
    let nonblock = sock.nonblock || (flags & MSG_DONTWAIT) != 0;
    let deadline = deadline_after(sock.rcv_timeout_ns);
    let (mut done, mut from) = (0, None);
    while done < len {
        let seen = fs_bridge::io_wait_gen();
        let to = buf_ptr.checked_add(done as u64).ok_or(EFAULT);
        let answer = match to.and_then(|to| link::read(&sock, to, len - done, flags & MSG_PEEK != 0, done == 0 && !nonblock)) {
            Ok(Moved::Some(size)) => {
                done += size;
                if flags & MSG_PEEK != 0 {
                    break;
                }
                continue;
            }
            Ok(Moved::Nothing) => Ok(Some(EAGAIN)),
            // The end, or an error, comes with the next call.
            Ok(Moved::Ask) if done > 0 => break,
            Ok(Moved::Ask) => to.and_then(|to| {
                let window = ensure_net_data_window();
                let size = len.min(window.as_ref().map_or(NET_INLINE_DATA_MAX, ServerWindow::size));
                let reply = receive_chunk(&sock, window.as_ref(), to, size, flags)?;
                if sock.learn_link(&reply) && reply.status == EAGAIN {
                    return Ok(None);
                }
                from = Some(reply.endpoint());
                Ok(Some(reply.status))
            }),
            Err(errno) => Err(errno),
        };
        match answer {
            // Now that the link is known, the bytes come by it.
            Ok(None) => {}
            Ok(Some(EAGAIN)) if done == 0 && !nonblock => {
                if !wait_net(&sock, seen, deadline)? {
                    return Err(EAGAIN);
                }
            }
            Ok(Some(got)) if got >= 0 => {
                done += (got as usize).min(len);
                fs_bridge::notify_io_event(sock.blob_id);
                break;
            }
            _ if done > 0 => break,
            Ok(Some(errno)) | Err(errno) => return Err(errno),
        }
    }
    Ok((done, from))
}

/// The answer of the server, once its bytes are in the memory of the program.
fn receive_chunk(sock: &ResolvedNetSocket, window: Option<&ServerWindow>, to: u64, size: usize, flags: u32) -> Result<NetReply, i64> {
    let flags = flags & !NET_FLAG_USE_DATA_WINDOW;
    if let Some(window) = window.filter(|_| size > NET_INLINE_DATA_MAX) {
        let _lock = lock_net_data_window()?;
        let flags = flags | NET_FLAG_USE_DATA_WINDOW;
        let reply = call_network(&make_msg_for(sock.owner_pid, NET_OP_RECVFROM, sock.handle()?, size as u64, 0, flags, 0))?;
        or_forget(window.read_to_user(0, to, usize::try_from(reply.status).unwrap_or(0).min(size)))?;
        return Ok(reply);
    }
    let msg = make_msg_for(sock.owner_pid, NET_OP_RECVFROM, sock.handle()?, size as u64, 0, flags, 0);
    let mut reply_raw = [0u8; core::mem::size_of::<NetReply>() + NET_INLINE_DATA_MAX];
    let given = call_network_raw(&msg, &[], &mut reply_raw)? - NET_REPLY_DATA_OFFSET;
    // SAFETY: `call_network_raw` succeeds with a whole `NetReply`, and any value of its bytes is good.
    let mut reply = unsafe { core::ptr::read_unaligned(reply_raw.as_ptr() as *const NetReply) };
    if reply.status > 0 {
        let got = (reply.status as usize).min(size).min(given);
        copy_to_user(to as *mut u8, reply_raw[NET_REPLY_DATA_OFFSET..].as_ptr(), got).map_err(|_| EFAULT)?;
        reply.status = got as i64;
    }
    Ok(reply)
}

pub fn net_sendmsg(fd: i32, msg_ptr: u64, flags: u32) -> Result<i64, i64> {
    if fd < 0 {
        return Err(EBADF);
    }
    if msg_ptr == 0 {
        return Err(EFAULT);
    }
    let pid = current_pid();
    if fs_bridge::fs_is_unix_socket_fd(fd as u32, pid) {
        return fs_bridge::fs_unix_sendmsg(fd as u32, msg_ptr, flags, pid)
            .map_err(|e| e.to_errno());
    }
    check_net_permission(crate::syscall::numbers::SYS_SENDMSG)?;
    let sock = resolve_net_fd(fd, pid)?;
    let msg = read_user_typed::<LinuxMsghdr>(msg_ptr).map_err(|_| EFAULT)?;
    send(sock, &read_parts(&msg)?, flags, msg.msg_name, msg.msg_namelen.into())
}

pub fn net_recvmsg(fd: i32, msg_ptr: u64, flags: u32) -> Result<i64, i64> {
    if fd < 0 {
        return Err(EBADF);
    }
    if msg_ptr == 0 {
        return Err(EFAULT);
    }
    let pid = current_pid();
    if fs_bridge::fs_is_unix_socket_fd(fd as u32, pid) {
        return fs_bridge::fs_unix_recvmsg(fd as u32, msg_ptr, flags, pid)
            .map_err(|e| e.to_errno());
    }
    check_net_permission(crate::syscall::numbers::SYS_RECVMSG)?;
    let sock = resolve_net_fd(fd, pid)?;
    let mut msg = read_user_typed::<LinuxMsghdr>(msg_ptr).map_err(|_| EFAULT)?;
    let (size, from) = receive(&sock, &read_parts(&msg)?, flags)?;
    msg.msg_namelen = match from.filter(|_| msg.msg_name != 0) {
        Some(from) => sockaddr::give(msg.msg_name, msg.msg_namelen, sock.is_v6, from)?,
        None => 0,
    };
    (msg.msg_flags, msg.msg_controllen) = (0, 0);
    write_user_typed::<LinuxMsghdr>(msg_ptr, msg).map_err(|_| EFAULT)?;
    Ok(size as i64)
}

pub fn net_setsockopt(
    fd: i32,
    level: i32,
    optname: i32,
    optval: u64,
    optlen: u32,
) -> Result<i64, i64> {
    if fd < 0 {
        return Err(EBADF);
    }
    let pid = current_pid();
    if fs_bridge::fs_is_unix_socket_fd(fd as u32, pid) {
        return fs_bridge::fs_unix_setsockopt(fd as u32, level, optname, optval, optlen, pid)
            .map_err(|e| e.to_errno());
    }
    let sock = resolve_net_fd(fd, pid)?;
    if optlen != 0 && optval == 0 {
        return Err(EFAULT);
    }

    if level == SOL_SOCKET && (optname == SO_RCVTIMEO || optname == SO_SNDTIMEO) {
        if optlen < core::mem::size_of::<fs_bridge::LinuxTimeval>() as u32 {
            return Err(EINVAL);
        }
        let tv = read_user_typed::<fs_bridge::LinuxTimeval>(optval).map_err(|_| EFAULT)?;
        if tv.tv_sec < 0 || tv.tv_usec < 0 || tv.tv_usec >= 1_000_000 {
            return Err(EINVAL);
        }
        let ns = (tv.tv_sec as u64)
            .saturating_mul(1_000_000_000)
            .saturating_add((tv.tv_usec as u64).saturating_mul(1_000));
        if let Some(blob_id) = sock.blob_id {
            let mut map = NET_SOCKET_MAP.lock();
            if let Some(m) = map.iter_mut().find(|m| m.blob_id == blob_id) {
                if optname == SO_RCVTIMEO {
                    m.rcv_timeout_ns = ns;
                } else {
                    m.snd_timeout_ns = ns;
                }
            }
        }
        return Ok(0);
    }

    let copy_len = (optlen as usize).min(NET_INLINE_DATA_MAX);
    let mut inline = [0u8; NET_INLINE_DATA_MAX];
    if copy_len != 0 && copy_from_user(inline.as_mut_ptr(), optval as *const u8, copy_len).is_err()
    {
        return Err(EFAULT);
    }
    let msg = make_msg_for(
        sock.owner_pid,
        NET_OP_SETSOCKOPT,
        sock.handle()?,
        level as u32 as u64,
        optname as u32 as u64,
        optlen,
        0,
    );
    let mut reply_buf = [0u8; core::mem::size_of::<NetReply>()];
    let n = call_network_raw(&msg, &inline[..copy_len], &mut reply_buf)?;
    if n < core::mem::size_of::<NetReply>() {
        return Err(EINVAL);
    }
    let reply = unsafe { core::ptr::read_unaligned(reply_buf.as_ptr() as *const NetReply) };
    if reply.status < 0 {
        return Err(reply.status);
    }
    Ok(0)
}

pub fn net_getsockopt(
    fd: i32,
    level: i32,
    optname: i32,
    optval: u64,
    optlen_ptr: u64,
) -> Result<i64, i64> {
    if fd < 0 {
        return Err(EBADF);
    }
    let pid = current_pid();
    if fs_bridge::fs_is_unix_socket_fd(fd as u32, pid) {
        return fs_bridge::fs_unix_getsockopt(fd as u32, level, optname, optval, optlen_ptr, pid)
            .map_err(|e| e.to_errno());
    }
    let sock = resolve_net_fd(fd, pid)?;

    if level == SOL_SOCKET && (optname == SO_RCVTIMEO || optname == SO_SNDTIMEO) {
        if optval == 0 || optlen_ptr == 0 {
            return Err(EFAULT);
        }
        let user_cap = read_user_typed::<u32>(optlen_ptr).map_err(|_| EFAULT)? as usize;
        if user_cap < core::mem::size_of::<fs_bridge::LinuxTimeval>() {
            return Err(EINVAL);
        }
        let ns = if optname == SO_RCVTIMEO {
            sock.rcv_timeout_ns
        } else {
            sock.snd_timeout_ns
        };
        let tv = fs_bridge::LinuxTimeval {
            tv_sec: (ns / 1_000_000_000) as i64,
            tv_usec: ((ns % 1_000_000_000) / 1_000) as i64,
        };
        write_user_typed(optval, tv).map_err(|_| EFAULT)?;
        write_user_typed(
            optlen_ptr,
            core::mem::size_of::<fs_bridge::LinuxTimeval>() as u32,
        )
        .map_err(|_| EFAULT)?;
        return Ok(0);
    }

    let reply = dispatch_for(
        sock.owner_pid,
        NET_OP_GETSOCKOPT,
        sock.handle()?,
        level as u32 as u64,
        optname as u32 as u64,
        0,
        0,
    )?;
    let val_len = (reply_u32(&reply, 8) as usize).clamp(4, 8);
    if optval != 0 {
        let user_cap = if optlen_ptr != 0 {
            read_user_typed::<u32>(optlen_ptr).map_err(|_| EFAULT)? as usize
        } else {
            val_len
        };
        let to_copy = val_len.min(user_cap);
        if to_copy != 0
            && copy_to_user(optval as *mut u8, reply.payload.as_ptr(), to_copy).is_err()
        {
            return Err(EFAULT);
        }
    }
    if optlen_ptr != 0 {
        let out_len = val_len as u32;
        if copy_to_user(
            optlen_ptr as *mut u8,
            &out_len as *const u32 as *const u8,
            core::mem::size_of::<u32>(),
        )
        .is_err()
        {
            return Err(EFAULT);
        }
    }
    Ok(0)
}
