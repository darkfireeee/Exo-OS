//! Pipes, sockets, events and what waits for them.

use crate::fs::exofs::syscall::object_fd::open_flags;

use super::super::{
    EPOLLET, EPOLLIN, EPOLLONESHOT, EPOLLRDHUP, EPOLL_CTL_ADD, EPOLL_CTL_MOD, FsBridgeError,
    LinuxEpollEvent, LinuxIovec, LinuxPollFd, LinuxStat, POLLIN, SEEK_SET, S_IFIFO, S_IFMT,
    fs_close, fs_epoll_create1, fs_epoll_ctl, fs_epoll_wait, fs_eventfd2, fs_lseek, fs_mkdir,
    fs_mknod, fs_open, fs_pipe2, fs_poll, fs_read, fs_socketpair, fs_splice, fs_stat, fs_tee,
    fs_unix_accept, fs_unix_bind, fs_unix_connect, fs_unix_getsockopt, fs_unix_listen,
    fs_unix_recvfrom, fs_unix_recvmsg, fs_unix_sendmsg, fs_unix_sendto, fs_unix_shutdown,
    fs_unix_socket, fs_vmsplice, fs_write,
};
use super::support::init_bridge;

#[test]
fn test_fs_pipe2_eventfd_and_poll_roundtrip() {
    init_bridge();

    let mut fds = [0i32; 2];
    assert_eq!(fs_pipe2(fds.as_mut_ptr() as u64, 0, 81).unwrap(), 0);

    let payload = *b"pipe-data";
    assert_eq!(
        fs_write(fds[1] as u32, payload.as_ptr() as u64, payload.len(), 81).unwrap(),
        payload.len() as i64
    );

    let mut pollfd = LinuxPollFd {
        fd: fds[0],
        events: POLLIN,
        revents: 0,
    };
    assert_eq!(fs_poll(&mut pollfd as *mut _ as u64, 1, 0, 81).unwrap(), 1);
    assert_ne!(pollfd.revents & POLLIN, 0);

    let mut out = [0u8; 16];
    let n = fs_read(fds[0] as u32, out.as_mut_ptr() as u64, out.len(), 81).unwrap() as usize;
    assert_eq!(&out[..n], &payload);
    assert_eq!(fs_close(fds[0] as u32, 81).unwrap(), 0);
    assert_eq!(fs_close(fds[1] as u32, 81).unwrap(), 0);

    let event_fd = fs_eventfd2(2, 0, 81).unwrap() as u32;
    let add = 3u64;
    assert_eq!(
        fs_write(event_fd, &add as *const _ as u64, size_of::<u64>(), 81).unwrap(),
        size_of::<u64>() as i64
    );
    let mut value = 0u64;
    assert_eq!(
        fs_read(event_fd, &mut value as *mut _ as u64, size_of::<u64>(), 81).unwrap(),
        size_of::<u64>() as i64
    );
    assert_eq!(value, 5);
    assert_eq!(fs_close(event_fd, 81).unwrap(), 0);
}

#[test]
fn test_fs_phase2_compat_splice_vmsplice_socketpair_mknod() {
    init_bridge();
    assert_eq!(fs_mkdir(b"/nodes", 0o755, 84).unwrap(), 0);
    assert_eq!(fs_mkdir(b"/splice", 0o755, 84).unwrap(), 0);

    assert_eq!(
        fs_mknod(b"/nodes/fifo0", S_IFIFO | 0o644, 0, 84).unwrap(),
        0
    );
    let mut stat = LinuxStat::default();
    assert_eq!(
        fs_stat(b"/nodes/fifo0", &mut stat as *mut _ as u64, 84).unwrap(),
        0
    );
    assert_eq!(stat.st_mode & S_IFMT, S_IFIFO);

    let mut pipe_a = [0i32; 2];
    let mut pipe_b = [0i32; 2];
    assert_eq!(fs_pipe2(pipe_a.as_mut_ptr() as u64, 0, 84).unwrap(), 0);
    assert_eq!(fs_pipe2(pipe_b.as_mut_ptr() as u64, 0, 84).unwrap(), 0);

    let vm_payload = *b"vmsplice";
    let iov = LinuxIovec {
        iov_base: vm_payload.as_ptr() as u64,
        iov_len: vm_payload.len() as u64,
    };
    assert_eq!(
        fs_vmsplice(pipe_a[1] as u32, &iov as *const _ as u64, 1, 0, 84).unwrap(),
        vm_payload.len() as i64
    );
    assert_eq!(
        fs_tee(pipe_a[0] as u32, pipe_b[1] as u32, vm_payload.len(), 0, 84).unwrap(),
        vm_payload.len() as i64
    );

    let mut tee_out = [0u8; 16];
    let n = fs_read(
        pipe_b[0] as u32,
        tee_out.as_mut_ptr() as u64,
        tee_out.len(),
        84,
    )
    .unwrap() as usize;
    assert_eq!(&tee_out[..n], &vm_payload);

    let file_fd = fs_open(
        b"/splice/out.bin",
        open_flags::O_CREAT | open_flags::O_RDWR | open_flags::O_TRUNC,
        0,
        84,
    )
    .unwrap() as u32;
    assert_eq!(
        fs_splice(pipe_a[0] as u32, 0, file_fd, 0, vm_payload.len(), 0, 84).unwrap(),
        vm_payload.len() as i64
    );
    assert_eq!(fs_lseek(file_fd, 0, SEEK_SET, 84).unwrap(), 0);
    let mut file_out = [0u8; 16];
    let n =
        fs_read(file_fd, file_out.as_mut_ptr() as u64, file_out.len(), 84).unwrap() as usize;
    assert_eq!(&file_out[..n], &vm_payload);

    let mut sv = [0i32; 2];
    assert_eq!(
        fs_socketpair(1, 1, 0, sv.as_mut_ptr() as u64, 84).unwrap(),
        0
    );
    let sock_payload = *b"sock";
    assert_eq!(
        fs_write(
            sv[0] as u32,
            sock_payload.as_ptr() as u64,
            sock_payload.len(),
            84
        )
        .unwrap(),
        sock_payload.len() as i64
    );
    let mut sock_out = [0u8; 8];
    let n = fs_read(
        sv[1] as u32,
        sock_out.as_mut_ptr() as u64,
        sock_out.len(),
        84,
    )
    .unwrap() as usize;
    assert_eq!(&sock_out[..n], &sock_payload);

    assert_eq!(fs_close(file_fd, 84).unwrap(), 0);
    assert_eq!(fs_close(pipe_a[0] as u32, 84).unwrap(), 0);
    assert_eq!(fs_close(pipe_a[1] as u32, 84).unwrap(), 0);
    assert_eq!(fs_close(pipe_b[0] as u32, 84).unwrap(), 0);
    assert_eq!(fs_close(pipe_b[1] as u32, 84).unwrap(), 0);
    assert_eq!(fs_close(sv[0] as u32, 84).unwrap(), 0);
    assert_eq!(fs_close(sv[1] as u32, 84).unwrap(), 0);
}

#[test]
fn test_fs_phase4_unix_shutdown_and_sockopts() {
    init_bridge();
    assert_eq!(fs_mkdir(b"/run", 0o755, 96).unwrap(), 0);
    let mut sv = [0i32; 2];
    assert_eq!(fs_socketpair(1, 1, 0, sv.as_mut_ptr() as u64, 96).unwrap(), 0);

    // SO_TYPE & SO_PEERCRED & SO_ERROR
    let mut stype: i32 = 0;
    let mut slen: u32 = 4;
    assert_eq!(
        fs_unix_getsockopt(sv[0] as u32, 1, 3, &mut stype as *mut i32 as u64, &mut slen as *mut u32 as u64, 96)
            .unwrap(),
        0
    );
    assert_eq!(stype, 1);

    #[repr(C)]
    struct Ucred { pid: i32, uid: u32, gid: u32 }
    let mut cred = Ucred { pid: -1, uid: 99, gid: 99 };
    let mut clen: u32 = 12;
    assert_eq!(
        fs_unix_getsockopt(sv[0] as u32, 1, 17, &mut cred as *mut Ucred as u64, &mut clen as *mut u32 as u64, 96)
            .unwrap(),
        0
    );
    assert_eq!(cred.pid, 96);

    // SHUT_WR causes EPIPE on writer and EOF (0) on reader
    assert_eq!(fs_unix_shutdown(sv[0] as u32, 1, 96).unwrap(), 0);
    assert_eq!(
        fs_unix_sendto(sv[0] as u32, b"x".as_ptr() as u64, 1, 0x4000, 0, 0, 96).unwrap_err(),
        FsBridgeError::BrokenPipe
    );
    let mut buf = [0u8; 4];
    assert_eq!(
        fs_unix_recvfrom(sv[1] as u32, buf.as_mut_ptr() as u64, 4, 0, 0, 0, 96).unwrap(),
        0
    );

    assert_eq!(fs_close(sv[0] as u32, 96).unwrap(), 0);
    assert_eq!(fs_close(sv[1] as u32, 96).unwrap(), 0);
}

#[test]
fn test_fs_phase5_epoll_packed_abi_et_oneshot_rdhup() {
    init_bridge();
    assert_eq!(core::mem::size_of::<LinuxEpollEvent>(), 12);

    let mut sv = [0i32; 2];
    assert_eq!(fs_socketpair(1, 1, 0, sv.as_mut_ptr() as u64, 97).unwrap(), 0);
    let epfd = fs_epoll_create1(0, 97).unwrap() as u32;

    // Register sv[1] with EPOLLIN | EPOLLET | EPOLLRDHUP
    let ev_in = LinuxEpollEvent {
        events: EPOLLIN | EPOLLET | EPOLLRDHUP,
        data: 0x1122_3344_5566_7788,
    };
    assert_eq!(
        fs_epoll_ctl(epfd, EPOLL_CTL_ADD, sv[1] as u32, &ev_in as *const _ as u64, 97).unwrap(),
        0
    );

    // Initially idle -> 0 events
    let mut out = [LinuxEpollEvent::default(); 4];
    assert_eq!(
        fs_epoll_wait(epfd, out.as_mut_ptr() as u64, 4, 0, 97).unwrap(),
        0
    );

    // Write from sv[0] -> EPOLLET triggers ONCE
    assert_eq!(
        fs_unix_sendto(sv[0] as u32, b"hello".as_ptr() as u64, 5, 0, 0, 0, 97).unwrap(),
        5
    );
    assert_eq!(
        fs_epoll_wait(epfd, out.as_mut_ptr() as u64, 4, 0, 97).unwrap(),
        1
    );
    let got_events = out[0].events;
    let got_data = out[0].data;
    assert_ne!(got_events & EPOLLIN, 0);
    assert_eq!(got_data, 0x1122_3344_5566_7788);

    // Without new edge/write, second EPOLLET wait returns 0 even with unread bytes
    assert_eq!(
        fs_epoll_wait(epfd, out.as_mut_ptr() as u64, 4, 0, 97).unwrap(),
        0
    );

    // Another write creates a fresh edge -> triggers again
    assert_eq!(
        fs_unix_sendto(sv[0] as u32, b"!".as_ptr() as u64, 1, 0, 0, 0, 97).unwrap(),
        1
    );
    assert_eq!(
        fs_epoll_wait(epfd, out.as_mut_ptr() as u64, 4, 0, 97).unwrap(),
        1
    );

    // Peer SHUT_WR triggers EPOLLRDHUP
    assert_eq!(fs_unix_shutdown(sv[0] as u32, 1, 97).unwrap(), 0);
    assert_eq!(
        fs_epoll_wait(epfd, out.as_mut_ptr() as u64, 4, 0, 97).unwrap(),
        1
    );
    let rdhup_events = out[0].events;
    assert_ne!(rdhup_events & EPOLLRDHUP, 0);

    // Re-arm with EPOLLONESHOT (level-triggered): fires once, then stays disarmed until MOD
    let ev_one = LinuxEpollEvent {
        events: EPOLLIN | EPOLLONESHOT,
        data: 0xAA,
    };
    assert_eq!(
        fs_epoll_ctl(epfd, EPOLL_CTL_MOD, sv[1] as u32, &ev_one as *const _ as u64, 97).unwrap(),
        0
    );
    assert_eq!(
        fs_epoll_wait(epfd, out.as_mut_ptr() as u64, 4, 0, 97).unwrap(),
        1
    );
    assert_eq!(
        fs_epoll_wait(epfd, out.as_mut_ptr() as u64, 4, 0, 97).unwrap(),
        0
    );

    assert_eq!(fs_close(epfd, 97).unwrap(), 0);
    assert_eq!(fs_close(sv[0] as u32, 97).unwrap(), 0);
    assert_eq!(fs_close(sv[1] as u32, 97).unwrap(), 0);
}

#[test]
fn test_fs_phase5_unix_abstract_listen_and_dgram_boundaries() {
    init_bridge();

    // Abstract namespace stream socket: must require listen(), reject before listen()
    let srv = fs_unix_socket(1, 1, 0, 98).unwrap() as u32;
    let cli = fs_unix_socket(1, 1, 0, 98).unwrap() as u32;
    let mut sun = [0u8; 110];
    sun[0] = 1; // AF_UNIX
    sun[2] = 0; // abstract namespace prefix
    let abs_name = b"exo-phase5-abs";
    sun[3..3 + abs_name.len()].copy_from_slice(abs_name);
    let addr_len = (3 + abs_name.len()) as u64;

    // listen before bind fails with EINVAL
    assert_eq!(fs_unix_listen(srv, 16, 98).unwrap_err(), FsBridgeError::Invalid);
    // bind abstract succeeds without touching ExoFS
    assert_eq!(
        fs_unix_bind(srv, sun.as_ptr() as u64, addr_len, 98).unwrap(),
        0
    );
    // connect before listen fails with ECONNREFUSED
    assert_eq!(
        fs_unix_connect(cli, sun.as_ptr() as u64, addr_len, 98).unwrap_err(),
        FsBridgeError::ConnRefused
    );
    assert_eq!(fs_unix_listen(srv, 16, 98).unwrap(), 0);
    assert_eq!(
        fs_unix_connect(cli, sun.as_ptr() as u64, addr_len, 98).unwrap(),
        0
    );
    let acc = fs_unix_accept(srv, 0, 0, 98).unwrap() as u32;
    assert_eq!(
        fs_unix_sendto(cli, b"ping".as_ptr() as u64, 4, 0, 0, 0, 98).unwrap(),
        4
    );
    let mut rx = [0u8; 16];
    assert_eq!(
        fs_unix_recvfrom(acc, rx.as_mut_ptr() as u64, 16, 0, 0, 0, 98).unwrap(),
        4
    );
    assert_eq!(&rx[..4], b"ping");

    assert_eq!(fs_close(acc, 98).unwrap(), 0);
    assert_eq!(fs_close(cli, 98).unwrap(), 0);
    assert_eq!(fs_close(srv, 98).unwrap(), 0);

    // SOCK_DGRAM abstract unconnected sendto/recvfrom with preserved packet boundaries
    let d_srv = fs_unix_socket(1, 2, 0, 98).unwrap() as u32;
    let d_cli = fs_unix_socket(1, 2, 0, 98).unwrap() as u32;
    let mut d_srv_addr = [0u8; 110];
    d_srv_addr[0] = 1;
    d_srv_addr[2] = 0;
    d_srv_addr[3..11].copy_from_slice(b"dgramsrv");
    let mut d_cli_addr = [0u8; 110];
    d_cli_addr[0] = 1;
    d_cli_addr[2] = 0;
    d_cli_addr[3..11].copy_from_slice(b"dgramcli");

    assert_eq!(fs_unix_bind(d_srv, d_srv_addr.as_ptr() as u64, 11, 98).unwrap(), 0);
    assert_eq!(fs_unix_bind(d_cli, d_cli_addr.as_ptr() as u64, 11, 98).unwrap(), 0);

    assert_eq!(
        fs_unix_sendto(d_cli, b"AAA".as_ptr() as u64, 3, 0, d_srv_addr.as_ptr() as u64, 11, 98)
            .unwrap(),
        3
    );
    assert_eq!(
        fs_unix_sendto(d_cli, b"BBBBB".as_ptr() as u64, 5, 0, d_srv_addr.as_ptr() as u64, 11, 98)
            .unwrap(),
        5
    );

    let mut src_out = [0u8; 110];
    let mut src_len: u32 = 110;
    let mut d_buf = [0u8; 32];
    // First datagram arrives with exact length 3 (boundary preserved!)
    assert_eq!(
        fs_unix_recvfrom(
            d_srv,
            d_buf.as_mut_ptr() as u64,
            32,
            0,
            src_out.as_mut_ptr() as u64,
            &mut src_len as *mut u32 as u64,
            98
        )
        .unwrap(),
        3
    );
    assert_eq!(&d_buf[..3], b"AAA");
    assert_eq!(src_len, 11);
    assert_eq!(&src_out[3..11], b"dgramcli");

    // Second datagram arrives separately with exact length 5
    assert_eq!(
        fs_unix_recvfrom(d_srv, d_buf.as_mut_ptr() as u64, 32, 0, 0, 0, 98).unwrap(),
        5
    );
    assert_eq!(&d_buf[..5], b"BBBBB");

    assert_eq!(fs_close(d_cli, 98).unwrap(), 0);
    assert_eq!(fs_close(d_srv, 98).unwrap(), 0);
}

#[test]
fn test_fs_phase5_scm_rights_peek_and_ctrunc_preserve_fds() {
    #[repr(C)]
    struct TestMsghdr {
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
    init_bridge();
    let mut sv = [0i32; 2];
    assert_eq!(fs_socketpair(1, 1, 0, sv.as_mut_ptr() as u64, 99).unwrap(), 0);

    let efd1 = fs_eventfd2(7, 0, 99).unwrap() as i32;
    let efd2 = fs_eventfd2(9, 0, 99).unwrap() as i32;

    // Build sendmsg with 2 FDs in SCM_RIGHTS
    let tx_payload = *b"fd";
    let tx_iov = LinuxIovec {
        iov_base: tx_payload.as_ptr() as u64,
        iov_len: tx_payload.len() as u64,
    };
    let mut cmsg_tx = [0u8; 32];
    let cmsg_len: u64 = 16 + 8; // header(16) + 2*i32(8)
    cmsg_tx[0..8].copy_from_slice(&cmsg_len.to_ne_bytes());
    cmsg_tx[8..12].copy_from_slice(&1i32.to_ne_bytes()); // SOL_SOCKET
    cmsg_tx[12..16].copy_from_slice(&1i32.to_ne_bytes()); // SCM_RIGHTS
    cmsg_tx[16..20].copy_from_slice(&efd1.to_ne_bytes());
    cmsg_tx[20..24].copy_from_slice(&efd2.to_ne_bytes());

    let tx_msg = TestMsghdr {
        msg_name: 0,
        msg_namelen: 0,
        _pad0: 0,
        msg_iov: &tx_iov as *const _ as u64,
        msg_iovlen: 1,
        msg_control: cmsg_tx.as_ptr() as u64,
        msg_controllen: 24,
        msg_flags: 0,
        _pad1: 0,
    };
    assert_eq!(
        fs_unix_sendmsg(sv[0] as u32, &tx_msg as *const _ as u64, 0, 99).unwrap(),
        2
    );

    // 1. MSG_PEEK must NOT consume or duplicate FDs (controllen -> 0, payload peeked)
    let mut peek_buf = [0u8; 4];
    let mut peek_iov = LinuxIovec {
        iov_base: peek_buf.as_mut_ptr() as u64,
        iov_len: 4,
    };
    let mut cmsg_peek = [0u8; 32];
    let mut peek_msg = TestMsghdr {
        msg_name: 0,
        msg_namelen: 0,
        _pad0: 0,
        msg_iov: &mut peek_iov as *mut _ as u64,
        msg_iovlen: 1,
        msg_control: cmsg_peek.as_mut_ptr() as u64,
        msg_controllen: 32,
        msg_flags: 0,
        _pad1: 0,
    };
    assert_eq!(
        fs_unix_recvmsg(sv[1] as u32, &mut peek_msg as *mut _ as u64, 2 /* MSG_PEEK */, 99)
            .unwrap(),
        2
    );
    assert_eq!(&peek_buf[..2], b"fd");
    assert_eq!(peek_msg.msg_controllen, 0);

    // 2. Receive with control buffer big enough for ONLY 1 FD (20 bytes) -> MSG_CTRUNC set,
    //    first FD delivered, second FD preserved for next recvmsg (not dropped!).
    let mut rx1_buf = [0u8; 1];
    let mut rx1_iov = LinuxIovec {
        iov_base: rx1_buf.as_mut_ptr() as u64,
        iov_len: 1,
    };
    let mut cmsg_small = [0u8; 20];
    let mut rx1_msg = TestMsghdr {
        msg_name: 0,
        msg_namelen: 0,
        _pad0: 0,
        msg_iov: &mut rx1_iov as *mut _ as u64,
        msg_iovlen: 1,
        msg_control: cmsg_small.as_mut_ptr() as u64,
        msg_controllen: 20,
        msg_flags: 0,
        _pad1: 0,
    };
    assert_eq!(
        fs_unix_recvmsg(sv[1] as u32, &mut rx1_msg as *mut _ as u64, 0, 99).unwrap(),
        1
    );
    assert_ne!(rx1_msg.msg_flags & 0x8 /* MSG_CTRUNC */, 0);
    let recv_fd1 = i32::from_ne_bytes([
        cmsg_small[16],
        cmsg_small[17],
        cmsg_small[18],
        cmsg_small[19],
    ]);
    assert!(recv_fd1 >= 0);

    // 3. Receive remaining byte + preserved second FD
    let mut rx2_buf = [0u8; 1];
    let mut rx2_iov = LinuxIovec {
        iov_base: rx2_buf.as_mut_ptr() as u64,
        iov_len: 1,
    };
    let mut cmsg_rem = [0u8; 32];
    let mut rx2_msg = TestMsghdr {
        msg_name: 0,
        msg_namelen: 0,
        _pad0: 0,
        msg_iov: &mut rx2_iov as *mut _ as u64,
        msg_iovlen: 1,
        msg_control: cmsg_rem.as_mut_ptr() as u64,
        msg_controllen: 32,
        msg_flags: 0,
        _pad1: 0,
    };
    assert_eq!(
        fs_unix_recvmsg(sv[1] as u32, &mut rx2_msg as *mut _ as u64, 0, 99).unwrap(),
        1
    );
    assert_eq!(rx2_msg.msg_flags & 0x8, 0);
    let recv_fd2 = i32::from_ne_bytes([
        cmsg_rem[16],
        cmsg_rem[17],
        cmsg_rem[18],
        cmsg_rem[19],
    ]);
    assert!(recv_fd2 >= 0);

    let mut v1 = 0u64;
    let mut v2 = 0u64;
    assert_eq!(fs_read(recv_fd1 as u32, &mut v1 as *mut u64 as u64, 8, 99).unwrap(), 8);
    assert_eq!(fs_read(recv_fd2 as u32, &mut v2 as *mut u64 as u64, 8, 99).unwrap(), 8);
    assert_eq!(v1, 7);
    assert_eq!(v2, 9);

    assert_eq!(fs_close(recv_fd1 as u32, 99).unwrap(), 0);
    assert_eq!(fs_close(recv_fd2 as u32, 99).unwrap(), 0);
    assert_eq!(fs_close(efd1 as u32, 99).unwrap(), 0);
    assert_eq!(fs_close(efd2 as u32, 99).unwrap(), 0);
    assert_eq!(fs_close(sv[0] as u32, 99).unwrap(), 0);
    assert_eq!(fs_close(sv[1] as u32, 99).unwrap(), 0);
}
