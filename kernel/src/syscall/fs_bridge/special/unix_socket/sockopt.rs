//! # syscall/fs_bridge/special/unix_socket/sockopt.rs — `setsockopt`/`getsockopt` (`SO_PEERCRED`, buffers, timeouts)

use core::mem::size_of;

use crate::fs::exofs::syscall::object_fd::OBJECT_TABLE;
use crate::syscall::fs_bridge::*;
use crate::syscall::validation::{read_user_typed, write_user_typed};

/// `setsockopt(fd, level, optname, optval, optlen)` on `AF_UNIX` socket.
pub fn fs_unix_setsockopt(
    fd: u32,
    level: i32,
    optname: i32,
    optval: u64,
    optlen: u32,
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
    if optlen != 0 && optval == 0 {
        return Err(FsBridgeError::Fault);
    }
    const SOL_SOCKET: i32 = 1;
    const SO_REUSEADDR: i32 = 2;
    const SO_SNDBUF: i32 = 7;
    const SO_RCVBUF: i32 = 8;
    const SO_PASSCRED: i32 = 16;
    const SO_RCVTIMEO: i32 = 20;
    const SO_SNDTIMEO: i32 = 21;
    if level != SOL_SOCKET {
        return Err(FsBridgeError::NoProtoOpt);
    }
    let mut meta = UNIX_SOCKET_META.lock();
    let Some(m) = meta.iter_mut().find(|m| m.blob_id == entry.blob_id) else {
        return Err(FsBridgeError::BadFd);
    };
    match optname {
        // As on Linux, a local socket has nothing to do with the first one, that is only read back.
        SO_REUSEADDR | SO_SNDBUF | SO_RCVBUF => {
            if optlen < 4 {
                return Err(FsBridgeError::Invalid);
            }
            let val = read_user_typed::<i32>(optval).map_err(|_| FsBridgeError::Fault)?;
            if optname == SO_REUSEADDR {
                m.reuseaddr = val != 0;
                return Ok(0);
            }
            // A box of letters is counted in letters, not in bytes.
            if m.sock_type == 2 {
                return Err(FsBridgeError::NoProtoOpt);
            }
            let size = (val.max(4096) as u32).min(SOCKET_MAX_CAPACITY as u32);
            let queue = if optname == SO_SNDBUF {
                m.sndbuf = size;
                // What is sent waits at the other end; `connect` does this if there is none yet.
                byte_queue::peer(&entry.blob_id)?
            } else {
                m.rcvbuf = size;
                entry.blob_id
            };
            byte_queue::set_room(&queue, size as usize);
            Ok(0)
        }
        SO_RCVTIMEO | SO_SNDTIMEO => {
            if optlen < 16 {
                return Err(FsBridgeError::Invalid);
            }
            let time = read_user_typed::<LinuxTimeval>(optval).map_err(|_| FsBridgeError::Fault)?;
            if time.tv_sec < 0 || !(0..1_000_000).contains(&time.tv_usec) {
                return Err(FsBridgeError::Invalid);
            }
            let ns = (time.tv_sec as u64).saturating_mul(1_000_000_000).saturating_add(time.tv_usec as u64 * 1_000);
            if optname == SO_RCVTIMEO {
                m.rcv_timeout_ns = ns;
            } else {
                m.snd_timeout_ns = ns;
            }
            Ok(0)
        }
        _ => Err(FsBridgeError::NoProtoOpt),
    }
}

/// `getsockopt(fd, level, optname, optval, optlen*)` on `AF_UNIX` socket.
pub fn fs_unix_getsockopt(
    fd: u32,
    level: i32,
    optname: i32,
    optval: u64,
    optlen_ptr: u64,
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
    if optval == 0 || optlen_ptr == 0 {
        return Err(FsBridgeError::Fault);
    }
    const SOL_SOCKET: i32 = 1;
    const SO_REUSEADDR: i32 = 2;
    const SO_TYPE: i32 = 3;
    const SO_ERROR: i32 = 4;
    const SO_SNDBUF: i32 = 7;
    const SO_RCVBUF: i32 = 8;
    const SO_PASSCRED: i32 = 16;
    const SO_PEERCRED: i32 = 17;
    const SO_RCVTIMEO: i32 = 20;
    const SO_SNDTIMEO: i32 = 21;
    if level != SOL_SOCKET {
        return Err(FsBridgeError::NoProtoOpt);
    }
    let user_len = read_user_typed::<u32>(optlen_ptr).map_err(|_| FsBridgeError::Fault)? as usize;
    match optname {
        SO_PEERCRED => {
            #[repr(C)]
            #[derive(Clone, Copy)]
            struct LinuxUcred {
                pid: i32,
                uid: u32,
                gid: u32,
            }
            if user_len < size_of::<LinuxUcred>() {
                return Err(FsBridgeError::Invalid);
            }
            // Those of the moment when they met, even if it has gone since.
            let known = UNIX_SOCKET_META.lock().iter().find(|meta| meta.blob_id == entry.blob_id).and_then(|meta| meta.peer);
            let (peer, uid, gid) = known.unwrap_or((0, u32::MAX, u32::MAX));
            let cred = LinuxUcred { pid: peer as i32, uid, gid };
            write_user_typed(optval, cred).map_err(|_| FsBridgeError::Fault)?;
            write_user_typed::<u32>(optlen_ptr, size_of::<LinuxUcred>() as u32)
                .map_err(|_| FsBridgeError::Fault)?;
            Ok(0)
        }
        SO_RCVTIMEO | SO_SNDTIMEO => {
            if user_len < size_of::<LinuxTimeval>() {
                return Err(FsBridgeError::Invalid);
            }
            let found = UNIX_SOCKET_META.lock().iter().find(|m| m.blob_id == entry.blob_id).map(|m| {
                if optname == SO_RCVTIMEO { m.rcv_timeout_ns } else { m.snd_timeout_ns }
            });
            let ns = found.ok_or(FsBridgeError::BadFd)?;
            let time = LinuxTimeval { tv_sec: (ns / 1_000_000_000) as i64, tv_usec: (ns % 1_000_000_000 / 1_000) as i64 };
            write_user_typed(optval, time).map_err(|_| FsBridgeError::Fault)?;
            write_user_typed::<u32>(optlen_ptr, size_of::<LinuxTimeval>() as u32).map_err(|_| FsBridgeError::Fault)?;
            Ok(0)
        }
        // Nothing is learnt after the fact on a local socket, and the credentials never travel with the bytes.
        SO_TYPE | SO_ERROR | SO_REUSEADDR | SO_PASSCRED | SO_SNDBUF | SO_RCVBUF => {
            if user_len < 4 {
                return Err(FsBridgeError::Invalid);
            }
            let val: i32 = {
                let mut meta = UNIX_SOCKET_META.lock();
                let Some(m) = meta.iter_mut().find(|m| m.blob_id == entry.blob_id) else {
                    return Err(FsBridgeError::BadFd);
                };
                match optname {
                    SO_TYPE => m.sock_type,
                    SO_REUSEADDR => i32::from(m.reuseaddr),
                    SO_SNDBUF => m.sndbuf as i32,
                    SO_RCVBUF => m.rcvbuf as i32,
                    _ => 0,
                }
            };
            write_user_typed::<i32>(optval, val).map_err(|_| FsBridgeError::Fault)?;
            write_user_typed::<u32>(optlen_ptr, 4).map_err(|_| FsBridgeError::Fault)?;
            Ok(0)
        }
        _ => Err(FsBridgeError::NoProtoOpt),
    }
}
