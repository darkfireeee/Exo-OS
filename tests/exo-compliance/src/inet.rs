//! TCP and UDP.

use super::raw::*;
use std::fs;
use std::io::{self, Read, Write};
use std::net::{
    Ipv4Addr, Shutdown, SocketAddr, SocketAddrV4, TcpListener, TcpStream, ToSocketAddrs, UdpSocket,
};
use std::os::fd::AsRawFd;
use std::thread;
use std::time::Duration;

// ─────────────────────────────────────────────────────────────────────────────
// T5: Loopback TCP (>1 MiB, concurrent accept, epoll, half-close, EINPROGRESS/SO_ERROR),
//     UDP (>512B), RFC 1035 DNS wire client + /etc/hosts + hostname
// ─────────────────────────────────────────────────────────────────────────────

pub(super) fn t5_tcp_loopback_1mb_and_epoll() -> Result<(), String> {
    let listener = TcpListener::bind("127.0.0.1:0").map_err(|e| format!("bind: {e}"))?;
    let addr = listener.local_addr().map_err(|e| format!("local_addr: {e}"))?;
    if addr.port() == 0 {
        return Err("listener ephemeral port was 0".into());
    }

    // Server handles:
    // - 3 concurrent echo connections (2 x 4KiB + 1 x 1MiB)
    // - 1 epoll + half-close test connection
    // - 1 nonblocking connect test connection
    let srv_handle = thread::spawn(move || -> Result<(), String> {
        // Phase A: 3 concurrent echo workers
        let mut workers = Vec::new();
        for _ in 0..3 {
            let (mut stream, _peer) = listener.accept().map_err(|e| format!("accept echo: {e}"))?;
            workers.push(thread::spawn(move || -> Result<(), String> {
                let mut buf = [0u8; 16384];
                loop {
                    match stream.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => stream.write_all(&buf[..n]).map_err(|e| format!("srv write: {e}"))?,
                        Err(e) => return Err(format!("srv read: {e}")),
                    }
                }
                let _ = stream.shutdown(Shutdown::Write);
                Ok(())
            }));
        }
        for w in workers {
            w.join().map_err(|_| "echo worker panic".to_string())??;
        }

        // Phase B: epoll on TcpStream + half-close FIN -> clean EOF -> reply still works
        let (mut hc_stream, _) = listener.accept().map_err(|e| format!("accept hc: {e}"))?;
        let epfd = unsafe { syscall1(SYS_EPOLL_CREATE1, 0) };
        if epfd < 0 {
            return Err("epoll_create1 for tcp failed".into());
        }
        let ev = EpollEvent { events: EPOLLIN | EPOLLOUT, data: 0x55 };
        if unsafe { syscall4(SYS_EPOLL_CTL, epfd as u64, EPOLL_CTL_ADD as u64, hc_stream.as_raw_fd() as u64, &ev as *const _ as u64) } != 0 {
            let _ = unsafe { syscall1(SYS_CLOSE, epfd as u64) };
            return Err("epoll_ctl ADD tcp failed".into());
        }
        let mut got = Vec::new();
        let mut tmp = [0u8; 64];
        let mut ev_out = [EpollEvent::default(); 2];
        loop {
            let r = unsafe { syscall4(SYS_EPOLL_WAIT, epfd as u64, ev_out.as_mut_ptr() as u64, 2, 5000) };
            if r <= 0 {
                let _ = unsafe { syscall1(SYS_CLOSE, epfd as u64) };
                return Err(format!("tcp epoll_wait timed out: {r}"));
            }
            if (ev_out[0].events & EPOLLIN) != 0 {
                match hc_stream.read(&mut tmp) {
                    Ok(0) => break, // clean EOF from peer FIN!
                    Ok(n) => got.extend_from_slice(&tmp[..n]),
                    Err(e) => {
                        let _ = unsafe { syscall1(SYS_CLOSE, epfd as u64) };
                        return Err(format!("hc read: {e}"));
                    }
                }
            }
        }
        let _ = unsafe { syscall1(SYS_CLOSE, epfd as u64) };
        if got != b"HALFCLOSE" {
            return Err(format!("half-close payload mismatch: {got:?}"));
        }
        hc_stream.write_all(b"STILL_ALIVE").map_err(|e| format!("hc reply: {e}"))?;
        let _ = hc_stream.shutdown(Shutdown::Write);

        // Phase C: accept nonblocking connect
        let (_nb_stream, _) = listener.accept().map_err(|e| format!("accept nb: {e}"))?;
        Ok(())
    });

    // Client Phase A: 2 concurrent 4 KiB clients + 1 concurrent 1 MiB bidirectional echo client
    let mut cli_handles = Vec::new();
    for cid in 0..2u8 {
        cli_handles.push(thread::spawn(move || -> Result<(), String> {
            let mut s = TcpStream::connect(addr).map_err(|e| format!("cli{cid} connect: {e}"))?;
            let data: Vec<u8> = (0..4096usize).map(|i| (i as u8).wrapping_add(cid * 71)).collect();
            let mut w = s.try_clone().map_err(|e| format!("clone: {e}"))?;
            let tx = data.clone();
            let wt = thread::spawn(move || -> io::Result<()> {
                w.write_all(&tx)?;
                w.shutdown(Shutdown::Write)?;
                Ok(())
            });
            let mut rx = Vec::with_capacity(4096);
            s.read_to_end(&mut rx).map_err(|e| format!("cli{cid} read: {e}"))?;
            wt.join().map_err(|_| "wt panic".to_string())?.map_err(|e| format!("wt err: {e}"))?;
            if rx != data {
                return Err(format!("cli{cid} echo mismatch len={}", rx.len()));
            }
            Ok(())
        }));
    }

    // 1 MiB (1,048,576 bytes) concurrent TCP stream echo!
    cli_handles.push(thread::spawn(move || -> Result<(), String> {
        const ONE_MIB: usize = 1024 * 1024;
        let mut s = TcpStream::connect(addr).map_err(|e| format!("1MiB connect: {e}"))?;
        let mut w = s.try_clone().map_err(|e| format!("1MiB clone: {e}"))?;
        let wt = thread::spawn(move || -> io::Result<()> {
            let mut chunk = [0u8; 16384];
            let mut sent = 0usize;
            while sent < ONE_MIB {
                for (i, b) in chunk.iter_mut().enumerate() {
                    *b = (((sent + i) * 13 + 5) & 0xff) as u8;
                }
                w.write_all(&chunk)?;
                sent += chunk.len();
            }
            w.shutdown(Shutdown::Write)?;
            Ok(())
        });
        let mut total = 0usize;
        let mut buf = [0u8; 16384];
        loop {
            match s.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    for i in 0..n {
                        let expect = (((total + i) * 13 + 5) & 0xff) as u8;
                        if buf[i] != expect {
                            return Err(format!("1MiB corruption at offset {}", total + i));
                        }
                    }
                    total += n;
                }
                Err(e) => return Err(format!("1MiB read at {total}: {e}")),
            }
        }
        wt.join().map_err(|_| "1MiB writer panic".to_string())?.map_err(|e| format!("1MiB write: {e}"))?;
        if total != ONE_MIB {
            return Err(format!("1MiB short echo: got {total}, expected {ONE_MIB}"));
        }
        Ok(())
    }));

    for ch in cli_handles {
        ch.join().map_err(|_| "cli panic".to_string())??;
    }

    // Client Phase B: Half-close FIN -> still receives server reply
    {
        let mut hc = TcpStream::connect(addr).map_err(|e| format!("hc connect: {e}"))?;
        hc.write_all(b"HALFCLOSE").map_err(|e| format!("hc write: {e}"))?;
        hc.shutdown(Shutdown::Write).map_err(|e| format!("hc shutdown: {e}"))?;
        let mut reply = Vec::new();
        hc.read_to_end(&mut reply).map_err(|e| format!("hc read reply: {e}"))?;
        if reply != b"STILL_ALIVE" {
            return Err(format!("hc reply mismatch: {reply:?}"));
        }
    }

    // Client Phase C: O_NONBLOCK connect -> EINPROGRESS + epoll EPOLLOUT + SO_ERROR == 0
    {
        let fd = unsafe {
            syscall3(
                SYS_SOCKET,
                AF_INET as u64,
                (SOCK_STREAM | SOCK_NONBLOCK) as u64,
                0,
            )
        };
        if fd < 0 {
            return Err(format!("nb socket failed: {fd}"));
        }
        let raw_addr = SockAddrIn {
            sin_family: AF_INET as u16,
            sin_port: addr.port().to_be(),
            sin_addr: [127, 0, 0, 1],
            sin_zero: [0; 8],
        };
        let crc = unsafe {
            syscall3(
                SYS_CONNECT,
                fd as u64,
                &raw_addr as *const SockAddrIn as u64,
                core::mem::size_of::<SockAddrIn>() as u64,
            )
        };
        if crc != 0 && crc != EINPROGRESS {
            let _ = unsafe { syscall1(SYS_CLOSE, fd as u64) };
            return Err(format!("nb connect expected 0 or EINPROGRESS, got {crc}"));
        }
        let epfd = unsafe { syscall1(SYS_EPOLL_CREATE1, 0) };
        let ev = EpollEvent { events: EPOLLOUT, data: 1 };
        let _ = unsafe { syscall4(SYS_EPOLL_CTL, epfd as u64, EPOLL_CTL_ADD as u64, fd as u64, &ev as *const _ as u64) };
        let mut ev_out = [EpollEvent::default(); 2];
        let er = unsafe { syscall4(SYS_EPOLL_WAIT, epfd as u64, ev_out.as_mut_ptr() as u64, 2, 5000) };
        let mut so_err: i32 = -1;
        let mut slen: u32 = 4;
        let grc = unsafe {
            syscall5(
                SYS_GETSOCKOPT,
                fd as u64,
                SOL_SOCKET as u64,
                SO_ERROR as u64,
                &mut so_err as *mut i32 as u64,
                &mut slen as *mut u32 as u64,
            )
        };
        let _ = unsafe { syscall1(SYS_CLOSE, epfd as u64) };
        let _ = unsafe { syscall1(SYS_CLOSE, fd as u64) };
        if er <= 0 || grc != 0 || so_err != 0 {
            return Err(format!("nb connect completion failed: er={er} grc={grc} so_err={so_err}"));
        }
    }

    srv_handle.join().map_err(|_| "tcp server panic".to_string())??;

    // Client Phase D: Connect to closed loopback port -> ECONNREFUSED
    let closed_port = {
        let tmp = TcpListener::bind("127.0.0.1:0").map_err(|e| format!("tmp bind: {e}"))?;
        tmp.local_addr().map_err(|e| format!("tmp addr: {e}"))?.port()
    };
    let closed_sa = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, closed_port));
    match TcpStream::connect_timeout(&closed_sa, Duration::from_secs(2)) {
        Err(e) if e.kind() == io::ErrorKind::ConnectionRefused => {}
        Err(e) => {
            // Accept ConnectionRefused (or raw errno 111)
            if e.raw_os_error() != Some(111) {
                return Err(format!("closed port expected ConnectionRefused, got {e:?}"));
            }
        }
        Ok(_) => return Err("connect to closed port unexpectedly succeeded".into()),
    }

    Ok(())
}

pub(super) fn t5_udp_large_dns_hostname() -> Result<(), String> {
    // 1. UDP loopback echo > 512 B (1400 bytes)
    let srv = UdpSocket::bind("127.0.0.1:0").map_err(|e| format!("udp srv bind: {e}"))?;
    let srv_addr = srv.local_addr().map_err(|e| format!("udp srv addr: {e}"))?;
    let cli = UdpSocket::bind("127.0.0.1:0").map_err(|e| format!("udp cli bind: {e}"))?;
    let _ = srv.set_read_timeout(Some(Duration::from_secs(3)));
    let _ = cli.set_read_timeout(Some(Duration::from_secs(3)));

    let big_dgram: Vec<u8> = (0..1400usize).map(|i| ((i * 7 + 3) & 0xff) as u8).collect();
    let expected = big_dgram.clone();
    let st = thread::spawn(move || -> Result<(), String> {
        let mut buf = [0u8; 2048];
        let (n, peer) = srv.recv_from(&mut buf).map_err(|e| format!("udp srv recv: {e}"))?;
        if n != 1400 || buf[..n] != expected[..] {
            return Err(format!("udp srv recv mismatch n={n}"));
        }
        let sn = srv.send_to(&buf[..n], peer).map_err(|e| format!("udp srv send: {e}"))?;
        if sn != 1400 {
            return Err(format!("udp srv send short {sn}"));
        }
        Ok(())
    });

    let sn = cli.send_to(&big_dgram, srv_addr).map_err(|e| format!("udp cli send: {e}"))?;
    if sn != 1400 {
        return Err(format!("udp cli send short {sn}"));
    }
    let mut rx = [0u8; 2048];
    let (rn, from) = cli.recv_from(&mut rx).map_err(|e| format!("udp cli recv: {e}"))?;
    st.join().map_err(|_| "udp srv panic".to_string())??;
    if rn != 1400 || from != srv_addr || rx[..rn] != big_dgram[..] {
        return Err(format!("udp cli echo mismatch rn={rn} from={from}"));
    }

    // 2. DNS localhost + /etc/hosts
    let local: Vec<SocketAddr> = ("localhost", 80)
        .to_socket_addrs()
        .map_err(|e| format!("lookup localhost: {e}"))?
        .collect();
    if !local.contains(&SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 80))) {
        return Err(format!("localhost resolution mismatch: {local:?}"));
    }

    let orig_hosts = fs::read_to_string("/etc/hosts").ok();
    let _ = fs::create_dir_all("/etc");
    fs::write("/etc/hosts", "127.0.0.1 localhost\n127.0.0.42 exo-comp-hosts.local\n")
        .map_err(|e| format!("write /etc/hosts: {e}"))?;
    let hosts_res = ("exo-comp-hosts.local", 8080)
        .to_socket_addrs()
        .map(|it| it.collect::<Vec<_>>());
    match orig_hosts {
        Some(prev) => {
            let _ = fs::write("/etc/hosts", prev);
        }
        None => {
            let _ = fs::remove_file("/etc/hosts");
        }
    }
    let hosts_addrs = hosts_res.map_err(|e| format!("/etc/hosts lookup failed: {e}"))?;
    if !hosts_addrs.contains(&SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(127, 0, 0, 42), 8080))) {
        return Err(format!("/etc/hosts addr mismatch: {hosts_addrs:?}"));
    }

    // 3. Live RFC 1035 DNS wire client test against local loopback mock DNS server (127.0.0.1:53)
    let dns_srv = UdpSocket::bind("127.0.0.1:53").map_err(|e| format!("bind 127.0.0.1:53: {e}"))?;
    let _ = dns_srv.set_read_timeout(Some(Duration::from_secs(4)));
    let orig_resolv = fs::read_to_string("/etc/resolv.conf").ok();
    fs::write("/etc/resolv.conf", "nameserver 127.0.0.1\n")
        .map_err(|e| format!("write /etc/resolv.conf: {e}"))?;

    let dns_thread = thread::spawn(move || -> Result<(), String> {
        let mut q = [0u8; 512];
        let (n, peer) = dns_srv.recv_from(&mut q).map_err(|e| format!("mock dns recv: {e}"))?;
        if n < 17 {
            return Err(format!("mock dns short query: {n}"));
        }
        // Build RFC 1035 response copying query header+question and adding pointer-compressed A RR
        let mut resp = Vec::with_capacity(n + 16);
        resp.extend_from_slice(&q[..n]);
        resp[2] = 0x81; // QR=1, RD=1
        resp[3] = 0x80; // RA=1, RCODE=0
        resp[6..8].copy_from_slice(&1u16.to_be_bytes()); // ANCOUNT = 1
        resp.extend_from_slice(&[0xC0, 0x0C]); // Name compression pointer -> offset 12
        resp.extend_from_slice(&1u16.to_be_bytes()); // TYPE A
        resp.extend_from_slice(&1u16.to_be_bytes()); // CLASS IN
        resp.extend_from_slice(&60u32.to_be_bytes()); // TTL
        resp.extend_from_slice(&4u16.to_be_bytes()); // RDLENGTH = 4
        resp.extend_from_slice(&[10, 99, 88, 77]); // 10.99.88.77
        dns_srv.send_to(&resp, peer).map_err(|e| format!("mock dns send: {e}"))?;
        Ok(())
    });

    let wire_res = ("dns-wire.exo.test", 443)
        .to_socket_addrs()
        .map(|it| it.collect::<Vec<_>>());
    match orig_resolv {
        Some(prev) => {
            let _ = fs::write("/etc/resolv.conf", prev);
        }
        None => {
            let _ = fs::remove_file("/etc/resolv.conf");
        }
    }
    dns_thread.join().map_err(|_| "mock dns panic".to_string())??;
    let wire_addrs = wire_res.map_err(|e| format!("RFC1035 DNS lookup failed: {e}"))?;
    if !wire_addrs.contains(&SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(10, 99, 88, 77), 443))) {
        return Err(format!("RFC1035 DNS answer mismatch: {wire_addrs:?}"));
    }

    // 4. Hostname via SYS_UNAME
    let mut uts = UtsName::default();
    let urc = unsafe { syscall1(SYS_UNAME, &mut uts as *mut UtsName as u64) };
    let node_len = uts.nodename.iter().position(|&b| b == 0).unwrap_or(uts.nodename.len());
    if urc != 0 || node_len == 0 {
        return Err(format!("uname hostname check failed: rc={urc} node_len={node_len}"));
    }
    Ok(())
}
