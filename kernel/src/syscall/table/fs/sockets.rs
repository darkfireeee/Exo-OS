//! # syscall/table/fs/sockets.rs — BSD Sockets network interface handlers

use crate::syscall::numbers::*;
use crate::syscall::table::common::*;
use crate::syscall::validation::IO_BUF_MAX;

/// `socket(domain, type, protocol)`.
pub fn sys_socket(domain: u64, ty: u64, protocol: u64, _a4: u64, _a5: u64, _a6: u64) -> i64 {
    stat_inc(SYS_SOCKET);
    if domain == 2 || domain == 10 {
        let caller_pid = crate::syscall::fast_path::syscall_current_pid();
        if caller_pid != 0
            && (crate::security::zero_trust::process_restrictions(caller_pid)
                & crate::security::zero_trust::restriction_flags::NO_INET)
                != 0
        {
            return EACCES;
        }
    }
    use crate::syscall::net_bridge;
    net_bridge::bridge_result(net_bridge::net_socket(
        domain as i32,
        ty as i32,
        protocol as i32,
    ))
}

#[inline]
fn check_no_inet_sockaddr(addr_ptr: u64, addr_len: u64) -> Result<(), i64> {
    let caller_pid = crate::syscall::fast_path::syscall_current_pid();
    if caller_pid == 0
        || (crate::security::zero_trust::process_restrictions(caller_pid)
            & crate::security::zero_trust::restriction_flags::NO_INET)
            == 0
    {
        return Ok(());
    }
    if addr_ptr != 0 && addr_len >= 2 {
        let mut fam_bytes = [0u8; 2];
        if crate::syscall::validation::copy_from_user(
            fam_bytes.as_mut_ptr(),
            addr_ptr as *const u8,
            2,
        )
        .is_ok()
        {
            let family = u16::from_ne_bytes(fam_bytes);
            if family == 2 || family == 10 {
                return Err(EACCES);
            }
        }
    }
    Ok(())
}

/// `connect(fd, sockaddr*, addrlen)`.
pub fn sys_connect(fd: u64, addr_ptr: u64, addr_len: u64, _a4: u64, _a5: u64, _a6: u64) -> i64 {
    stat_inc(SYS_CONNECT);
    if let Err(e) = check_no_inet_sockaddr(addr_ptr, addr_len) {
        return e;
    }
    use crate::syscall::net_bridge;
    net_bridge::bridge_result(net_bridge::net_connect(fd as i32, addr_ptr, addr_len))
}

/// `bind(fd, sockaddr*, addrlen)`.
pub fn sys_bind(fd: u64, addr_ptr: u64, addr_len: u64, _a4: u64, _a5: u64, _a6: u64) -> i64 {
    stat_inc(SYS_BIND);
    if let Err(e) = check_no_inet_sockaddr(addr_ptr, addr_len) {
        return e;
    }
    use crate::syscall::net_bridge;
    net_bridge::bridge_result(net_bridge::net_bind(fd as i32, addr_ptr, addr_len))
}

/// `listen(fd, backlog)`.
pub fn sys_listen(fd: u64, backlog: u64, _a3: u64, _a4: u64, _a5: u64, _a6: u64) -> i64 {
    stat_inc(SYS_LISTEN);
    use crate::syscall::net_bridge;
    net_bridge::bridge_result(net_bridge::net_listen(fd as i32, backlog as i32))
}

/// `accept(fd, sockaddr*, socklen_t*)`.
pub fn sys_accept(fd: u64, addr_ptr: u64, addr_len_ptr: u64, _a4: u64, _a5: u64, _a6: u64) -> i64 {
    stat_inc(SYS_ACCEPT);
    use crate::syscall::net_bridge;
    net_bridge::bridge_result(net_bridge::net_accept(fd as i32, addr_ptr, addr_len_ptr))
}

/// `sendto(fd, buf, len, flags, sockaddr*, addrlen)`.
pub fn sys_sendto(
    fd: u64,
    buf_ptr: u64,
    len: u64,
    flags: u64,
    addr_ptr: u64,
    addr_len: u64,
) -> i64 {
    stat_inc(SYS_SENDTO);
    if len as usize as u64 != len || len as usize > IO_BUF_MAX {
        return E2BIG;
    }
    use crate::syscall::net_bridge;
    net_bridge::bridge_result(net_bridge::net_sendto(
        fd as i32,
        buf_ptr,
        len as usize,
        flags as u32,
        addr_ptr,
        addr_len,
    ))
}

/// `recvfrom(fd, buf, len, flags, sockaddr*, socklen_t*)`.
pub fn sys_recvfrom(
    fd: u64,
    buf_ptr: u64,
    len: u64,
    flags: u64,
    addr_ptr: u64,
    addr_len_ptr: u64,
) -> i64 {
    stat_inc(SYS_RECVFROM);
    if len as usize as u64 != len || len as usize > IO_BUF_MAX {
        return E2BIG;
    }
    use crate::syscall::net_bridge;
    net_bridge::bridge_result(net_bridge::net_recvfrom(
        fd as i32,
        buf_ptr,
        len as usize,
        flags as u32,
        addr_ptr,
        addr_len_ptr,
    ))
}

/// `sendmsg(fd, msghdr*, flags)`.
pub fn sys_sendmsg(fd: u64, msg_ptr: u64, flags: u64, _a4: u64, _a5: u64, _a6: u64) -> i64 {
    stat_inc(SYS_SENDMSG);
    use crate::syscall::net_bridge;
    net_bridge::bridge_result(net_bridge::net_sendmsg(fd as i32, msg_ptr, flags as u32))
}

/// `recvmsg(fd, msghdr*, flags)`.
pub fn sys_recvmsg(fd: u64, msg_ptr: u64, flags: u64, _a4: u64, _a5: u64, _a6: u64) -> i64 {
    stat_inc(SYS_RECVMSG);
    use crate::syscall::net_bridge;
    net_bridge::bridge_result(net_bridge::net_recvmsg(fd as i32, msg_ptr, flags as u32))
}

/// `shutdown(fd, how)`.
pub fn sys_shutdown(fd: u64, how: u64, _a3: u64, _a4: u64, _a5: u64, _a6: u64) -> i64 {
    stat_inc(SYS_SHUTDOWN);
    use crate::syscall::net_bridge;
    net_bridge::bridge_result(net_bridge::net_shutdown(fd as i32, how as i32))
}

/// `getsockname(fd, sockaddr*, socklen_t*)`.
pub fn sys_getsockname(
    fd: u64,
    addr_ptr: u64,
    addr_len_ptr: u64,
    _a4: u64,
    _a5: u64,
    _a6: u64,
) -> i64 {
    stat_inc(SYS_GETSOCKNAME);
    use crate::syscall::net_bridge;
    net_bridge::bridge_result(net_bridge::net_getsockname(
        fd as i32,
        addr_ptr,
        addr_len_ptr,
    ))
}

/// `getpeername(fd, sockaddr*, socklen_t*)`.
pub fn sys_getpeername(
    fd: u64,
    addr_ptr: u64,
    addr_len_ptr: u64,
    _a4: u64,
    _a5: u64,
    _a6: u64,
) -> i64 {
    stat_inc(SYS_GETPEERNAME);
    use crate::syscall::net_bridge;
    net_bridge::bridge_result(net_bridge::net_getpeername(
        fd as i32,
        addr_ptr,
        addr_len_ptr,
    ))
}

/// `socketpair(domain, type, protocol, sv)`.
pub fn sys_socketpair(domain: u64, ty: u64, protocol: u64, sv_ptr: u64, _a5: u64, _a6: u64) -> i64 {
    stat_inc(SYS_SOCKETPAIR);
    use crate::syscall::net_bridge;
    let pid = current_pid_u32();
    net_bridge::bridge_result(net_bridge::net_socketpair(
        domain as i32,
        ty as i32,
        protocol as i32,
        sv_ptr,
        pid,
    ))
}

/// `setsockopt(fd, level, optname, optval, optlen)`.
pub fn sys_setsockopt(
    fd: u64,
    level: u64,
    optname: u64,
    optval: u64,
    optlen: u64,
    _a6: u64,
) -> i64 {
    stat_inc(SYS_SETSOCKOPT);
    use crate::syscall::net_bridge;
    net_bridge::bridge_result(net_bridge::net_setsockopt(
        fd as i32,
        level as i32,
        optname as i32,
        optval,
        optlen as u32,
    ))
}

/// `getsockopt(fd, level, optname, optval, optlen*)`.
pub fn sys_getsockopt(
    fd: u64,
    level: u64,
    optname: u64,
    optval: u64,
    optlen_ptr: u64,
    _a6: u64,
) -> i64 {
    stat_inc(SYS_GETSOCKOPT);
    use crate::syscall::net_bridge;
    net_bridge::bridge_result(net_bridge::net_getsockopt(
        fd as i32,
        level as i32,
        optname as i32,
        optval,
        optlen_ptr,
    ))
}

/// `net_resolve(name, name_len, port, addrs_out, addrs_cap, flags)` — network/TLS
/// plan phase 4: resolve through the network policy Arbiter, which admits the
/// returned addresses for the caller.
pub fn sys_net_resolve(
    name_ptr: u64,
    name_len: u64,
    port: u64,
    addrs_out: u64,
    addrs_cap: u64,
    flags: u64,
) -> i64 {
    stat_inc(SYS_NET_RESOLVE);
    let caller_pid = crate::syscall::fast_path::syscall_current_pid();
    if caller_pid != 0
        && (crate::security::zero_trust::process_restrictions(caller_pid)
            & crate::security::zero_trust::restriction_flags::NO_INET)
            != 0
    {
        return EACCES;
    }
    use crate::syscall::net_bridge;
    net_bridge::bridge_result(net_bridge::net_resolve(
        name_ptr, name_len, port, addrs_out, addrs_cap, flags,
    ))
}

/// `net_ready(handles, count)`: see `net_bridge::sockets_ready`.
pub fn sys_net_ready(handles: u64, count: u64, _a3: u64, _a4: u64, _a5: u64, _a6: u64) -> i64 {
    stat_inc(SYS_NET_READY);
    use crate::syscall::net_bridge;
    net_bridge::bridge_result(net_bridge::sockets_ready(handles, count).map(|()| 0))
}
