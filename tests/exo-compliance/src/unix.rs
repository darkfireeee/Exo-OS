//! Local sockets, `epoll`, windows.

use super::raw::*;
use std::thread;
use std::time::{Duration, Instant};

// ─────────────────────────────────────────────────────────────────────────────
// T4: AF_UNIX (abstract, SOCK_DGRAM, SO_PEERCRED, SCM_RIGHTS), epoll, Wayland
// ─────────────────────────────────────────────────────────────────────────────

pub(super) fn t4_unix_dgram_scm_rights() -> Result<(), String> {
    // 1. Abstract namespace SOCK_STREAM + listen() requirement + SO_PEERCRED
    let srv = unsafe { syscall3(SYS_SOCKET, AF_UNIX as u64, SOCK_STREAM as u64, 0) };
    let cli = unsafe { syscall3(SYS_SOCKET, AF_UNIX as u64, SOCK_STREAM as u64, 0) };
    if srv < 0 || cli < 0 {
        return Err(format!("unix socket failed: srv={srv} cli={cli}"));
    }
    let mut sun = [0u8; 110];
    sun[0..2].copy_from_slice(&(AF_UNIX as u16).to_ne_bytes());
    sun[2] = 0; // abstract namespace
    let name = b"exo_comp_abs_s";
    sun[3..3 + name.len()].copy_from_slice(name);
    let alen = (3 + name.len()) as u64;

    if unsafe { syscall2(SYS_LISTEN, srv as u64, 8) } >= 0 {
        return Err("listen before bind should fail".into());
    }
    if unsafe { syscall3(SYS_BIND, srv as u64, sun.as_ptr() as u64, alen) } != 0 {
        return Err("abstract bind failed".into());
    }
    if unsafe { syscall3(SYS_CONNECT, cli as u64, sun.as_ptr() as u64, alen) } != ECONNREFUSED {
        return Err("connect before listen should return ECONNREFUSED".into());
    }
    if unsafe { syscall2(SYS_LISTEN, srv as u64, 8) } != 0 {
        return Err("abstract listen failed".into());
    }
    if unsafe { syscall3(SYS_CONNECT, cli as u64, sun.as_ptr() as u64, alen) } != 0 {
        return Err("abstract connect failed".into());
    }
    let acc = unsafe { syscall3(SYS_ACCEPT, srv as u64, 0, 0) };
    if acc < 0 {
        return Err(format!("abstract accept failed: {acc}"));
    }

    let mut cred = Ucred::default();
    let mut clen = core::mem::size_of::<Ucred>() as u32;
    let grc = unsafe {
        syscall5(
            SYS_GETSOCKOPT,
            acc as u64,
            SOL_SOCKET as u64,
            SO_PEERCRED as u64,
            &mut cred as *mut Ucred as u64,
            &mut clen as *mut u32 as u64,
        )
    };
    let my_pid = unsafe { syscall0(SYS_GETPID) } as i32;
    if grc != 0 || cred.pid != my_pid {
        return Err(format!("SO_PEERCRED mismatch: rc={grc} got={} want={my_pid}", cred.pid));
    }

    let _ = unsafe { syscall6(SYS_SENDTO, cli as u64, b"ABS_OK".as_ptr() as u64, 6, 0, 0, 0) };
    let mut rx = [0u8; 16];
    let rn = unsafe { syscall6(SYS_RECVFROM, acc as u64, rx.as_mut_ptr() as u64, 16, 0, 0, 0) };
    let _ = unsafe { syscall1(SYS_CLOSE, acc as u64) };
    let _ = unsafe { syscall1(SYS_CLOSE, cli as u64) };
    let _ = unsafe { syscall1(SYS_CLOSE, srv as u64) };
    if rn != 6 || &rx[..6] != b"ABS_OK" {
        return Err(format!("abstract stream echo failed: rn={rn}"));
    }

    // 2. AF_UNIX SOCK_DGRAM unconnected sendto/recvfrom with preserved boundaries
    let ds = unsafe { syscall3(SYS_SOCKET, AF_UNIX as u64, SOCK_DGRAM as u64, 0) };
    let dc = unsafe { syscall3(SYS_SOCKET, AF_UNIX as u64, SOCK_DGRAM as u64, 0) };
    let mut sa_s = [0u8; 110];
    sa_s[0..2].copy_from_slice(&(AF_UNIX as u16).to_ne_bytes());
    sa_s[3..14].copy_from_slice(b"exo_dg_srv1");
    let mut sa_c = [0u8; 110];
    sa_c[0..2].copy_from_slice(&(AF_UNIX as u16).to_ne_bytes());
    sa_c[3..14].copy_from_slice(b"exo_dg_cli1");
    if unsafe { syscall3(SYS_BIND, ds as u64, sa_s.as_ptr() as u64, 14) } != 0
        || unsafe { syscall3(SYS_BIND, dc as u64, sa_c.as_ptr() as u64, 14) } != 0
    {
        return Err("dgram bind failed".into());
    }
    let s1 = unsafe { syscall6(SYS_SENDTO, dc as u64, b"ONE".as_ptr() as u64, 3, 0, sa_s.as_ptr() as u64, 14) };
    let s2 = unsafe { syscall6(SYS_SENDTO, dc as u64, b"TWOTWO".as_ptr() as u64, 6, 0, sa_s.as_ptr() as u64, 14) };
    if s1 != 3 || s2 != 6 {
        return Err(format!("dgram sendto failed: s1={s1} s2={s2}"));
    }
    let mut dbuf = [0u8; 32];
    let mut src_out = [0u8; 110];
    let mut src_len = 110u32;
    let r1 = unsafe {
        syscall6(
            SYS_RECVFROM,
            ds as u64,
            dbuf.as_mut_ptr() as u64,
            32,
            0,
            src_out.as_mut_ptr() as u64,
            &mut src_len as *mut u32 as u64,
        )
    };
    if r1 != 3 || &dbuf[..3] != b"ONE" || src_len != 14 || &src_out[3..14] != b"exo_dg_cli1" {
        return Err(format!("dgram pkt1 mismatch: r1={r1} src_len={src_len}"));
    }
    let r2 = unsafe { syscall6(SYS_RECVFROM, ds as u64, dbuf.as_mut_ptr() as u64, 32, 0, 0, 0) };
    let _ = unsafe { syscall1(SYS_CLOSE, dc as u64) };
    let _ = unsafe { syscall1(SYS_CLOSE, ds as u64) };
    if r2 != 6 || &dbuf[..6] != b"TWOTWO" {
        return Err(format!("dgram pkt2 boundary mismatch: r2={r2}"));
    }

    // 3. SCM_RIGHTS: MSG_PEEK zero FD leak + MSG_CTRUNC preserves remaining FD
    let mut sv = [0i32; 2];
    if unsafe { syscall4(SYS_SOCKETPAIR, AF_UNIX as u64, SOCK_STREAM as u64, 0, sv.as_mut_ptr() as u64) } != 0 {
        return Err("socketpair failed".into());
    }
    let efd1 = unsafe { syscall2(SYS_EVENTFD2, 11, 0) } as i32;
    let efd2 = unsafe { syscall2(SYS_EVENTFD2, 22, 0) } as i32;
    if efd1 < 0 || efd2 < 0 {
        return Err("eventfd2 failed".into());
    }
    let tx_b = *b"XY";
    let tx_iov = Iovec { iov_base: tx_b.as_ptr() as u64, iov_len: 2 };
    let mut cmsg_tx = [0u8; 32];
    cmsg_tx[0..8].copy_from_slice(&24u64.to_ne_bytes());
    cmsg_tx[8..12].copy_from_slice(&SOL_SOCKET.to_ne_bytes());
    cmsg_tx[12..16].copy_from_slice(&SCM_RIGHTS.to_ne_bytes());
    cmsg_tx[16..20].copy_from_slice(&efd1.to_ne_bytes());
    cmsg_tx[20..24].copy_from_slice(&efd2.to_ne_bytes());
    let tx_hdr = Msghdr {
        msg_iov: &tx_iov as *const _ as u64,
        msg_iovlen: 1,
        msg_control: cmsg_tx.as_ptr() as u64,
        msg_controllen: 24,
        ..Default::default()
    };
    if unsafe { syscall3(SYS_SENDMSG, sv[0] as u64, &tx_hdr as *const _ as u64, 0) } != 2 {
        return Err("sendmsg SCM_RIGHTS failed".into());
    }

    // MSG_PEEK must NOT consume/leak FDs
    let mut pbuf = [0u8; 4];
    let mut piov = Iovec { iov_base: pbuf.as_mut_ptr() as u64, iov_len: 4 };
    let mut cmsg_peek = [0u8; 32];
    let mut phdr = Msghdr {
        msg_iov: &mut piov as *mut _ as u64,
        msg_iovlen: 1,
        msg_control: cmsg_peek.as_mut_ptr() as u64,
        msg_controllen: 32,
        ..Default::default()
    };
    let prc = unsafe { syscall3(SYS_RECVMSG, sv[1] as u64, &mut phdr as *mut _ as u64, MSG_PEEK as u64) };
    if prc != 2 || &pbuf[..2] != b"XY" || phdr.msg_controllen != 0 {
        return Err(format!("SCM_RIGHTS MSG_PEEK failed: prc={prc} clen={}", phdr.msg_controllen));
    }

    // Receive with 1-FD control buffer (20B) -> MSG_CTRUNC, delivers efd1, preserves efd2
    let mut r1b = [0u8; 1];
    let mut r1iov = Iovec { iov_base: r1b.as_mut_ptr() as u64, iov_len: 1 };
    let mut cmsg1 = [0u8; 20];
    let mut r1hdr = Msghdr {
        msg_iov: &mut r1iov as *mut _ as u64,
        msg_iovlen: 1,
        msg_control: cmsg1.as_mut_ptr() as u64,
        msg_controllen: 20,
        ..Default::default()
    };
    if unsafe { syscall3(SYS_RECVMSG, sv[1] as u64, &mut r1hdr as *mut _ as u64, 0) } != 1
        || (r1hdr.msg_flags & MSG_CTRUNC) == 0
    {
        return Err(format!("SCM_RIGHTS MSG_CTRUNC missing: flags={:#x}", r1hdr.msg_flags));
    }
    let rx_fd1 = i32::from_ne_bytes([cmsg1[16], cmsg1[17], cmsg1[18], cmsg1[19]]);

    // Second recvmsg gets preserved efd2
    let mut r2b = [0u8; 1];
    let mut r2iov = Iovec { iov_base: r2b.as_mut_ptr() as u64, iov_len: 1 };
    let mut cmsg2 = [0u8; 32];
    let mut r2hdr = Msghdr {
        msg_iov: &mut r2iov as *mut _ as u64,
        msg_iovlen: 1,
        msg_control: cmsg2.as_mut_ptr() as u64,
        msg_controllen: 32,
        ..Default::default()
    };
    if unsafe { syscall3(SYS_RECVMSG, sv[1] as u64, &mut r2hdr as *mut _ as u64, 0) } != 1
        || (r2hdr.msg_flags & MSG_CTRUNC) != 0
    {
        return Err("second recvmsg failed or still truncated".into());
    }
    let rx_fd2 = i32::from_ne_bytes([cmsg2[16], cmsg2[17], cmsg2[18], cmsg2[19]]);

    let mut v1 = 0u64;
    let mut v2 = 0u64;
    let n1 = unsafe { syscall3(SYS_READ, rx_fd1 as u64, &mut v1 as *mut u64 as u64, 8) };
    let n2 = unsafe { syscall3(SYS_READ, rx_fd2 as u64, &mut v2 as *mut u64 as u64, 8) };
    for fd in [rx_fd1, rx_fd2, efd1, efd2, sv[0], sv[1]] {
        let _ = unsafe { syscall1(SYS_CLOSE, fd as u64) };
    }
    if n1 != 8 || n2 != 8 || v1 != 11 || v2 != 22 {
        return Err(format!("SCM_RIGHTS eventfd values mismatch: v1={v1} v2={v2}"));
    }
    Ok(())
}

pub(super) fn t4_epoll_event_driven() -> Result<(), String> {
    let mut sv = [0i32; 2];
    if unsafe { syscall4(SYS_SOCKETPAIR, AF_UNIX as u64, SOCK_STREAM as u64, 0, sv.as_mut_ptr() as u64) } != 0 {
        return Err("socketpair failed".into());
    }
    let epfd = unsafe { syscall1(SYS_EPOLL_CREATE1, 0) };
    if epfd < 0 {
        return Err(format!("epoll_create1 failed: {epfd}"));
    }
    let ev = EpollEvent {
        events: EPOLLIN | EPOLLET | EPOLLRDHUP,
        data: 0xDEAD_BEEF_CAFE_1234,
    };
    if unsafe { syscall4(SYS_EPOLL_CTL, epfd as u64, EPOLL_CTL_ADD as u64, sv[1] as u64, &ev as *const _ as u64) } != 0 {
        return Err("epoll_ctl ADD failed".into());
    }

    let mut out = [EpollEvent::default(); 4];
    if unsafe { syscall4(SYS_EPOLL_WAIT, epfd as u64, out.as_mut_ptr() as u64, 4, 0) } != 0 {
        return Err("idle epoll_wait should return 0".into());
    }

    // Event-driven wakeup from another thread
    let wfd = sv[0];
    let writer = thread::spawn(move || {
        thread::sleep(Duration::from_millis(40));
        let _ = unsafe { syscall3(SYS_WRITE, wfd as u64, b"EDGE".as_ptr() as u64, 4) };
        thread::sleep(Duration::from_millis(80));
        let _ = unsafe { syscall2(SYS_SHUTDOWN, wfd as u64, 1) };
    });

    let n = unsafe { syscall4(SYS_EPOLL_WAIT, epfd as u64, out.as_mut_ptr() as u64, 4, 5000) };
    let ev0_events = out[0].events;
    let ev0_data = out[0].data;
    if n != 1 || (ev0_events & EPOLLIN) == 0 || ev0_data != 0xDEAD_BEEF_CAFE_1234 {
        return Err(format!("EPOLLET wakeup mismatch: n={n} ev={ev0_events:#x} data={ev0_data:#x}"));
    }
    // Without fresh edge, second wait returns 0 even with unread bytes
    if unsafe { syscall4(SYS_EPOLL_WAIT, epfd as u64, out.as_mut_ptr() as u64, 4, 0) } != 0 {
        return Err("EPOLLET re-triggered without fresh edge".into());
    }

    // Wait for peer SHUT_WR -> EPOLLRDHUP
    let n2 = unsafe { syscall4(SYS_EPOLL_WAIT, epfd as u64, out.as_mut_ptr() as u64, 4, 5000) };
    let ev1_events = out[0].events;
    if n2 != 1 || (ev1_events & EPOLLRDHUP) == 0 {
        return Err(format!("EPOLLRDHUP missing: n2={n2} ev={ev1_events:#x}"));
    }

    // EPOLLONESHOT: fires once, disarmed until MOD
    let ev_one = EpollEvent { events: EPOLLIN | EPOLLONESHOT, data: 77 };
    if unsafe { syscall4(SYS_EPOLL_CTL, epfd as u64, EPOLL_CTL_MOD as u64, sv[1] as u64, &ev_one as *const _ as u64) } != 0 {
        return Err("epoll_ctl MOD ONESHOT failed".into());
    }
    let n3 = unsafe { syscall4(SYS_EPOLL_WAIT, epfd as u64, out.as_mut_ptr() as u64, 4, 0) };
    let n4 = unsafe { syscall4(SYS_EPOLL_WAIT, epfd as u64, out.as_mut_ptr() as u64, 4, 0) };
    let _ = writer.join();
    for fd in [epfd as i32, sv[0], sv[1]] {
        let _ = unsafe { syscall1(SYS_CLOSE, fd as u64) };
    }
    if n3 != 1 || n4 != 0 {
        return Err(format!("EPOLLONESHOT failed: first={n3} second={n4}"));
    }
    Ok(())
}

pub(crate) fn t4_wayland_live_ipc() -> Result<(), String> {
    let fd = unsafe { syscall3(SYS_SOCKET, AF_UNIX as u64, SOCK_STREAM as u64, 0) };
    if fd < 0 {
        return Err(format!("wayland unix socket failed: {fd}"));
    }
    let mut sun = [0u8; 110];
    sun[0..2].copy_from_slice(&(AF_UNIX as u16).to_ne_bytes());
    let path = b"/run/user/wayland-0";
    sun[2..2 + path.len()].copy_from_slice(path);
    let alen = (2 + path.len() + 1) as u64;
    let crc = unsafe { syscall3(SYS_CONNECT, fd as u64, sun.as_ptr() as u64, alen) };
    if crc != 0 {
        let _ = unsafe { syscall1(SYS_CLOSE, fd as u64) };
        return Err(format!("connect /run/user/wayland-0 failed: {crc}"));
    }

    // Wayland wire requests:
    // 1. wl_display(1)::get_registry(opcode=1, size=12) new_id=2
    // 2. wl_display(1)::sync(opcode=0, size=12) new_id=3
    let mut req = [0u8; 24];
    req[0..4].copy_from_slice(&1u32.to_ne_bytes());
    req[4..8].copy_from_slice(&((12u32 << 16) | 1u32).to_ne_bytes());
    req[8..12].copy_from_slice(&2u32.to_ne_bytes());
    req[12..16].copy_from_slice(&1u32.to_ne_bytes());
    req[16..20].copy_from_slice(&((12u32 << 16) | 0u32).to_ne_bytes());
    req[20..24].copy_from_slice(&3u32.to_ne_bytes());

    let wn = unsafe { syscall3(SYS_WRITE, fd as u64, req.as_ptr() as u64, req.len() as u64) };
    if wn != 24 {
        let _ = unsafe { syscall1(SYS_CLOSE, fd as u64) };
        return Err(format!("wayland write failed: {wn}"));
    }

    let epfd = unsafe { syscall1(SYS_EPOLL_CREATE1, 0) };
    let ev = EpollEvent { events: EPOLLIN, data: 1 };
    let _ = unsafe { syscall4(SYS_EPOLL_CTL, epfd as u64, EPOLL_CTL_ADD as u64, fd as u64, &ev as *const _ as u64) };

    let mut wire = Vec::new();
    let mut globals = 0usize;
    let mut sync_done = false;
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut ev_out = [EpollEvent::default(); 2];
    let mut tmp = [0u8; 1024];

    while !sync_done && Instant::now() < deadline {
        let ready = unsafe { syscall4(SYS_EPOLL_WAIT, epfd as u64, ev_out.as_mut_ptr() as u64, 2, 500) };
        if ready <= 0 {
            continue;
        }
        let n = unsafe { syscall3(SYS_READ, fd as u64, tmp.as_mut_ptr() as u64, tmp.len() as u64) };
        if n <= 0 {
            break;
        }
        wire.extend_from_slice(&tmp[..n as usize]);
        let mut pos = 0usize;
        while pos + 8 <= wire.len() {
            let obj = u32::from_ne_bytes([wire[pos], wire[pos + 1], wire[pos + 2], wire[pos + 3]]);
            let word = u32::from_ne_bytes([wire[pos + 4], wire[pos + 5], wire[pos + 6], wire[pos + 7]]);
            let opcode = word & 0xffff;
            let size = (word >> 16) as usize;
            if size < 8 || pos + size > wire.len() {
                break;
            }
            if obj == 2 && opcode == 0 {
                globals += 1;
            } else if obj == 3 && opcode == 0 {
                sync_done = true;
            }
            pos += size;
        }
        if pos > 0 {
            wire.drain(..pos);
        }
    }

    let _ = unsafe { syscall1(SYS_CLOSE, epfd as u64) };
    let _ = unsafe { syscall1(SYS_CLOSE, fd as u64) };

    if !sync_done || globals < 2 {
        return Err(format!("wayland roundtrip incomplete: sync_done={sync_done} globals={globals}"));
    }
    Ok(())
}
