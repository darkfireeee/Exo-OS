//! Descriptors, sockets, shared memory and windows between programs.

use crate::raw::*;
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};
use super::SELF_BIN;

// ─────────────────────────────────────────────────────────────────────────────
// S2: SCM_RIGHTS Zero-Trust type filtering, anti-cycle, and in-flight quotas
// ─────────────────────────────────────────────────────────────────────────────

fn send_scm_fds(sock: i32, fds: &[i32]) -> i64 {
    let payload = [b'S'];
    let iov = Iovec {
        iov_base: payload.as_ptr() as u64,
        iov_len: 1,
    };
    let cmsg_len = 16 + fds.len() * 4;
    let mut ctrl = vec![0u8; cmsg_len.max(32)];
    ctrl[0..8].copy_from_slice(&(cmsg_len as u64).to_ne_bytes());
    ctrl[8..12].copy_from_slice(&SOL_SOCKET.to_ne_bytes());
    ctrl[12..16].copy_from_slice(&SCM_RIGHTS.to_ne_bytes());
    for (i, fd) in fds.iter().enumerate() {
        let off = 16 + i * 4;
        ctrl[off..off + 4].copy_from_slice(&fd.to_ne_bytes());
    }
    let hdr = Msghdr {
        msg_iov: &iov as *const _ as u64,
        msg_iovlen: 1,
        msg_control: ctrl.as_ptr() as u64,
        msg_controllen: cmsg_len as u64,
        ..Default::default()
    };
    unsafe { syscall3(SYS_SENDMSG, sock as u64, &hdr as *const _ as u64, MSG_DONTWAIT as u64) }
}

pub(super) fn test_s2_scm_rights_zerotrust() -> Result<(), String> {
    let mut sv = [0i32; 2];
    if unsafe { syscall4(SYS_SOCKETPAIR, AF_UNIX as u64, SOCK_STREAM as u64, 0, sv.as_mut_ptr() as u64) } != 0 {
        return Err("socketpair failed".into());
    }

    // 1. Sending AF_UNIX socket fd over SCM_RIGHTS (cycle/GC attack) MUST return -EPERM
    let sock_rc = send_scm_fds(sv[0], &[sv[0]]);
    if sock_rc != EPERM {
        let _ = unsafe { syscall1(SYS_CLOSE, sv[0] as u64) };
        let _ = unsafe { syscall1(SYS_CLOSE, sv[1] as u64) };
        return Err(format!("SCM_RIGHTS socket fd expected EPERM (-1), got {sock_rc}"));
    }

    // 2. Sending epoll fd over SCM_RIGHTS MUST return -EPERM
    let epfd = unsafe { syscall1(SYS_EPOLL_CREATE1, 0) } as i32;
    let ep_rc = send_scm_fds(sv[0], &[epfd]);
    let _ = unsafe { syscall1(SYS_CLOSE, epfd as u64) };
    if ep_rc != EPERM {
        let _ = unsafe { syscall1(SYS_CLOSE, sv[0] as u64) };
        let _ = unsafe { syscall1(SYS_CLOSE, sv[1] as u64) };
        return Err(format!("SCM_RIGHTS epoll fd expected EPERM (-1), got {ep_rc}"));
    }

    // 3. Sending TTY fd (stdin = 0) over SCM_RIGHTS MUST return -EPERM
    let tty_rc = send_scm_fds(sv[0], &[0]);
    if tty_rc != EPERM {
        let _ = unsafe { syscall1(SYS_CLOSE, sv[0] as u64) };
        let _ = unsafe { syscall1(SYS_CLOSE, sv[1] as u64) };
        return Err(format!("SCM_RIGHTS TTY fd 0 expected EPERM (-1), got {tty_rc}"));
    }

    // 4. In-flight quota flood (> 16 eventfds on one socket) MUST return -EMFILE
    let mut efds = Vec::new();
    let mut hit_emfile = false;
    for _ in 0..20 {
        let efd = unsafe { syscall2(SYS_EVENTFD2, 1, 0) } as i32;
        if efd < 0 {
            break;
        }
        efds.push(efd);
        let rc = send_scm_fds(sv[0], &[efd]);
        if rc == EMFILE {
            hit_emfile = true;
            break;
        }
        if rc < 0 {
            for f in efds {
                let _ = unsafe { syscall1(SYS_CLOSE, f as u64) };
            }
            let _ = unsafe { syscall1(SYS_CLOSE, sv[0] as u64) };
            let _ = unsafe { syscall1(SYS_CLOSE, sv[1] as u64) };
            return Err(format!("SCM_RIGHTS flood unexpected errno {rc}"));
        }
    }
    for f in efds {
        let _ = unsafe { syscall1(SYS_CLOSE, f as u64) };
    }
    let _ = unsafe { syscall1(SYS_CLOSE, sv[0] as u64) };
    let _ = unsafe { syscall1(SYS_CLOSE, sv[1] as u64) };
    if !hit_emfile {
        return Err("SCM_RIGHTS flood did not trigger EMFILE (-24) at quota=16".into());
    }
    Ok(())
}

// ─────────────────────────────────────────────────────────────────────────────
// S3: Pledge confinement, abstract Unix denial, Ring 1 endpoint isolation
// ─────────────────────────────────────────────────────────────────────────────

pub(super) fn test_s3_pledge_abstract_and_ring1() -> Result<(), String> {
    let out = Command::new(SELF_BIN)
        .args(["--sec-helper", "sec-s3-child"])
        .output()
        .map_err(|e| format!("spawn sec-s3-child: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "sec-s3-child failed ({}): {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(())
}

// ─────────────────────────────────────────────────────────────────────────────
// S4: Kernel quotas (`EPOLL_WATCHES` cap), concurrent `MAP_FIXED`, guard page
// ─────────────────────────────────────────────────────────────────────────────

pub(super) fn test_s4_quotas_contention_and_guard() -> Result<(), String> {
    // 1. Hit per-PID epoll watch quota (512) using 8 epoll fds x 70 eventfds = 560 watches
    let mut epfds = Vec::new();
    let mut efds = Vec::new();
    for _ in 0..8 {
        let ep = unsafe { syscall1(SYS_EPOLL_CREATE1, 0) } as i32;
        if ep < 0 {
            break;
        }
        epfds.push(ep);
    }
    for _ in 0..70 {
        let efd = unsafe { syscall2(SYS_EVENTFD2, 0, 0) } as i32;
        if efd < 0 {
            break;
        }
        efds.push(efd);
    }
    let mut hit_cap = false;
    'outer: for &ep in &epfds {
        for &efd in &efds {
            let ev = EpollEvent {
                events: EPOLLIN,
                data: efd as u64,
            };
            let rc = unsafe {
                syscall4(
                    SYS_EPOLL_CTL,
                    ep as u64,
                    EPOLL_CTL_ADD as u64,
                    efd as u64,
                    &ev as *const _ as u64,
                )
            };
            if rc == ENOSPC || rc == -12 {
                hit_cap = true;
                break 'outer;
            }
        }
    }
    for f in efds {
        let _ = unsafe { syscall1(SYS_CLOSE, f as u64) };
    }
    for f in epfds {
        let _ = unsafe { syscall1(SYS_CLOSE, f as u64) };
    }
    if !hit_cap {
        return Err("EPOLL_WATCHES per-PID quota (512) did not reject with ENOSPC/ENOMEM".into());
    }

    // 2. Concurrent thread + mmap/MAP_FIXED/munmap contention (8 threads x 8 iterations)
    let mut handles = Vec::new();
    for _ in 0..8 {
        handles.push(thread::spawn(|| -> Result<(), String> {
            for _ in 0..8 {
                let p = unsafe {
                    syscall6(
                        SYS_MMAP,
                        0,
                        8192,
                        PROT_READ | PROT_WRITE,
                        MAP_PRIVATE | MAP_ANONYMOUS,
                        u64::MAX,
                        0,
                    )
                };
                if p <= 0 {
                    return Err(format!("mmap failed: {p}"));
                }
                let p2 = unsafe {
                    syscall6(
                        SYS_MMAP,
                        p as u64,
                        4096,
                        PROT_READ | PROT_WRITE,
                        MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED,
                        u64::MAX,
                        0,
                    )
                };
                if p2 != p {
                    let _ = unsafe { syscall2(SYS_MUNMAP, p as u64, 8192) };
                    return Err(format!("MAP_FIXED remap mismatch: {p2} != {p}"));
                }
                unsafe {
                    core::ptr::write_volatile(p2 as *mut u8, 0xA5);
                }
                let _ = unsafe { syscall2(SYS_MUNMAP, p as u64, 8192) };
            }
            Ok(())
        }));
    }
    for h in handles {
        h.join().map_err(|_| "mmap stress thread panicked".to_string())??;
    }

    // 3. Hardware PROT_NONE guard page -> SIGSEGV
    let g_out = Command::new(SELF_BIN)
        .args(["--case", "t2_guard_page_sigsegv"])
        .output()
        .map_err(|e| format!("spawn guard test: {e}"))?;
    let st_s = g_out.status.to_string();
    if !st_s.contains("signal: 11") && g_out.status.code() != Some(139) {
        return Err(format!("guard page did not deliver SIGSEGV: {st_s}"));
    }
    Ok(())
}

// ─────────────────────────────────────────────────────────────────────────────
// S5: `memfd` `F_SEAL_SHRINK`, malicious Wayland fuzzing, compositor liveness
// ─────────────────────────────────────────────────────────────────────────────

fn connect_wayland_unix() -> Result<i32, String> {
    let fd = unsafe { syscall3(SYS_SOCKET, AF_UNIX as u64, SOCK_STREAM as u64, 0) };
    if fd < 0 {
        return Err(format!("wayland socket failed: {fd}"));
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
    Ok(fd as i32)
}

fn push_wl_msg(buf: &mut Vec<u8>, obj: u32, opcode: u16, words: &[u32]) {
    let total = 8 + words.len() * 4;
    let hdr = ((total as u32) << 16) | (opcode as u32);
    buf.extend_from_slice(&obj.to_ne_bytes());
    buf.extend_from_slice(&hdr.to_ne_bytes());
    for &w in words {
        buf.extend_from_slice(&w.to_ne_bytes());
    }
}

pub(super) fn test_s5_shm_seal_and_wayland_fuzz() -> Result<(), String> {
    // 1. memfd F_SEAL_SHRINK blocks shrinking via ftruncate with -EPERM
    let name = b"s5-seal-test\0";
    let mfd = unsafe { syscall2(SYS_MEMFD_CREATE, name.as_ptr() as u64, MFD_ALLOW_SEALING) } as i32;
    if mfd < 0 {
        return Err(format!("memfd_create failed: {mfd}"));
    }
    if unsafe { syscall2(SYS_FTRUNCATE, mfd as u64, 4096) } != 0 {
        let _ = unsafe { syscall1(SYS_CLOSE, mfd as u64) };
        return Err("initial ftruncate(4096) failed".into());
    }
    let add_rc = unsafe { syscall3(SYS_FCNTL, mfd as u64, F_ADD_SEALS, F_SEAL_SHRINK) };
    let seals = unsafe { syscall3(SYS_FCNTL, mfd as u64, F_GET_SEALS, 0) };
    let shrink_rc = unsafe { syscall2(SYS_FTRUNCATE, mfd as u64, 0) };
    if add_rc != 0 || seals < 0 || ((seals as u64) & F_SEAL_SHRINK) == 0 || shrink_rc != EPERM {
        let _ = unsafe { syscall1(SYS_CLOSE, mfd as u64) };
        return Err(format!(
            "memfd F_SEAL_SHRINK check failed: add={add_rc} seals={seals:#x} shrink={shrink_rc}"
        ));
    }

    // 2. Malicious Wayland client: sends valid sealed pool then create_buffer with stride=0xFFFF_FFFF
    let wfd = connect_wayland_unix()?;
    let mut init_wire = Vec::new();
    // wl_display(1).get_registry(new_id=2)
    push_wl_msg(&mut init_wire, 1, 1, &[2]);
    // wl_registry(2).bind(name=2 [wl_shm], iface="wl_shm", version=1, new_id=4)
    {
        let mut bind = Vec::new();
        bind.extend_from_slice(&2u32.to_ne_bytes()); // name = 2 (wl_shm)
        let iface = b"wl_shm\0\0";
        bind.extend_from_slice(&7u32.to_ne_bytes()); // str len including NUL
        bind.extend_from_slice(iface);
        bind.extend_from_slice(&1u32.to_ne_bytes()); // version
        bind.extend_from_slice(&4u32.to_ne_bytes()); // new_id = 4
        let total = 8 + bind.len();
        init_wire.extend_from_slice(&2u32.to_ne_bytes());
        init_wire.extend_from_slice(&(((total as u32) << 16) | 0u32).to_ne_bytes());
        init_wire.extend_from_slice(&bind);
    }
    let _ = unsafe {
        syscall3(
            SYS_WRITE,
            wfd as u64,
            init_wire.as_ptr() as u64,
            init_wire.len() as u64,
        )
    };

    // wl_shm(4).create_pool(new_id=5, size=4096) with SCM_RIGHTS(mfd)
    let mut pool_wire = Vec::new();
    push_wl_msg(&mut pool_wire, 4, 0, &[5, 4096]);
    // Malicious wl_shm_pool(5).create_buffer(id=6, off=0, w=64, h=64, stride=0xFFFF_FFFF, fmt=0)
    push_wl_msg(&mut pool_wire, 5, 0, &[6, 0, 64, 64, u32::MAX, 0]);
    let iov = Iovec {
        iov_base: pool_wire.as_ptr() as u64,
        iov_len: pool_wire.len() as u64,
    };
    let mut ctrl = [0u8; 24];
    ctrl[0..8].copy_from_slice(&20u64.to_ne_bytes());
    ctrl[8..12].copy_from_slice(&SOL_SOCKET.to_ne_bytes());
    ctrl[12..16].copy_from_slice(&SCM_RIGHTS.to_ne_bytes());
    ctrl[16..20].copy_from_slice(&mfd.to_ne_bytes());
    let hdr = Msghdr {
        msg_iov: &iov as *const _ as u64,
        msg_iovlen: 1,
        msg_control: ctrl.as_ptr() as u64,
        msg_controllen: 20,
        ..Default::default()
    };
    let _ = unsafe { syscall3(SYS_SENDMSG, wfd as u64, &hdr as *const _ as u64, 0) };
    let _ = unsafe { syscall1(SYS_CLOSE, mfd as u64) };

    // Wait briefly for compositor to reject & close the malicious connection
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut buf = [0u8; 256];
    let mut peer_closed = false;
    while Instant::now() < deadline {
        let rc = unsafe {
            syscall6(
                SYS_RECVFROM,
                wfd as u64,
                buf.as_mut_ptr() as u64,
                buf.len() as u64,
                MSG_DONTWAIT as u64,
                0,
                0,
            )
        };
        if rc == 0 || (rc < 0 && rc != EAGAIN) {
            peer_closed = true;
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    let _ = unsafe { syscall1(SYS_CLOSE, wfd as u64) };
    if !peer_closed {
        return Err("exo_compositor did not disconnect malicious stride-overflow client".into());
    }

    // 3. Verify compositor & fb_server remain 100% healthy for a benign client
    crate::t4_wayland_live_ipc()
        .map_err(|e| format!("healthy wayland follow-up failed after fuzz: {e}"))?;
    Ok(())
}
