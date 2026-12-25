//! # servers/exosh
#![allow(dead_code, unused_imports)]
use core::cell::UnsafeCell;
use core::panic::PanicInfo;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use core::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use exo_syscall_abi as syscall;

use super::*;
use crate::types::*;
use crate::util::*;
use crate::terminal::*;
use crate::exec::*;

pub fn cmd_ping(rest: &[u8]) {
    let (host, tail) = next_arg(rest);
    let (target_host, addr, tail_args) = if host.is_empty() {
        write_all(b"ping: target not specified, pinging QEMU gateway 10.0.2.2 (count 4)...\n");
        (b"10.0.2.2" as &[u8], IpAddr::V4(Ipv4Addr::new(10, 0, 2, 2)), tail)
    } else {
        let Some(parsed_addr) = resolve_host(b"ping", host, 0) else { return };
        (host, parsed_addr, tail)
    };
    let (count_arg, _) = next_arg(tail_args);
    let count = if count_arg.is_empty() {
        4
    } else {
        parse_u64(count_arg).unwrap_or(4).min(32)
    };

    let mut fd = -1i64;
    let mut attempts = 0usize;
    while attempts < 3 {
        fd = unsafe {
            let protocol = if addr.is_ipv4() { IPPROTO_ICMP } else { IPPROTO_ICMPV6 };
            syscall::syscall3(syscall::SYS_SOCKET, domain_of(addr), SOCK_RAW, protocol)
        };
        if fd >= 0 {
            break;
        }
        if sleep_ms_interruptible(50) {
            write_all(b"^C\n");
            return;
        }
        attempts += 1;
    }
    if fd < 0 {
        print_errno(b"ping socket", fd);
        return;
    }

    let any = if addr.is_ipv4() { IpAddr::V4(Ipv4Addr::UNSPECIFIED) } else { IpAddr::V6(Ipv6Addr::UNSPECIFIED) };
    let bind_addr = sockaddr(any, PING_IDENT);
    let bind_rc = unsafe {
        syscall::syscall3(
            syscall::SYS_BIND,
            fd as u64,
            bind_addr.as_ptr() as u64,
            bind_addr.len() as u64,
        )
    };
    if bind_rc < 0 {
        print_errno(b"ping bind", bind_rc);
        let _ = close_fd(fd);
        return;
    }

    let sockaddr = sockaddr(addr, 0);
    let rc = unsafe {
        syscall::syscall3(
            syscall::SYS_CONNECT,
            fd as u64,
            sockaddr.as_ptr() as u64,
            sockaddr.len() as u64,
        )
    };
    if rc < 0 {
        print_errno(b"ping connect", rc);
        let _ = close_fd(fd);
        return;
    }

    write_all(b"PING ");
    write_bytes(target_host);
    write_all(b" via ExoNet V5 NetGrant\n");

    let mut seq = 0u64;
    while seq < count {
        let Some(start) = monotonic_ns() else {
            write_all(b"ping: clock unavailable\n");
            break;
        };
        let packet = icmp_echo_request(seq as u16, addr.is_ipv6());
        let send_rc = unsafe {
            syscall::syscall6(
                syscall::SYS_SENDTO,
                fd as u64,
                packet.as_ptr() as u64,
                packet.len() as u64,
                0,
                0,
                0,
            )
        };
        if send_rc < 0 {
            print_errno(b"ping sendto", send_rc);
            break;
        }
        let mut recv_buf = [0u8; 64];
        let mut from = [0u8; 28];
        let mut recv_rc = EAGAIN;
        let mut attempts = 0usize;
        let mut interrupted = false;
        while attempts < 100 {
            if check_interrupt_poll() {
                interrupted = true;
                break;
            }
            // On the first packet (seq == 0), smoltcp first emits an ARP request and drops the ICMP packet.
            // Re-transmit the ICMP packet after 20 ms once the ARP Reply is received by network_server.
            if (attempts == 2 || attempts == 10) && seq == 0 {
                let _ = unsafe {
                    syscall::syscall6(
                        syscall::SYS_SENDTO,
                        fd as u64,
                        packet.as_ptr() as u64,
                        packet.len() as u64,
                        0,
                        0,
                        0,
                    )
                };
            }
            let mut from_len = from.len() as u32;
            recv_rc = unsafe {
                syscall::syscall6(
                    syscall::SYS_RECVFROM,
                    fd as u64,
                    recv_buf.as_mut_ptr() as u64,
                    recv_buf.len() as u64,
                    0x40, // MSG_DONTWAIT to keep the loop responsive to Ctrl+C
                    from.as_mut_ptr() as u64,
                    &mut from_len as *mut u32 as u64,
                )
            };
            if recv_rc >= 0 && icmp_echo_reply_matches(&recv_buf[..recv_rc as usize], seq as u16, addr.is_ipv6()) {
                break;
            }
            recv_rc = EAGAIN;
            sleep_ms(10);
            attempts += 1;
        }
        if interrupted {
            write_all(b"^C\n--- ping interrupted ---\n");
            break;
        }
        let elapsed = monotonic_ns().unwrap_or(start).saturating_sub(start);
        if recv_rc == EAGAIN {
            write_all(b"ping: timeout waiting for ICMP echo reply from ");
            write_bytes(target_host);
            write_all(b" (seq=");
            write_u64(seq);
            write_all(b")\n");
            seq = seq.saturating_add(1);
            continue;
        }
        if recv_rc < 0 {
            print_errno(b"ping recvfrom", recv_rc);
            break;
        }
        write_u64(recv_rc as u64);
        write_all(b" bytes from ");
        write_display(addr);
        write_all(b": seq=");
        write_u64(seq);
        write_all(b" time=");
        write_u64(elapsed / 1_000);
        write_all(b"us\n");
        seq = seq.saturating_add(1);
        if seq < count {
            if sleep_ms_interruptible(250) {
                write_all(b"^C\n--- ping interrupted ---\n");
                break;
            }
        }
    }

    let _ = close_fd(fd);
}

pub fn icmp_echo_request(seq: u16, is_v6: bool) -> [u8; PING_PACKET_LEN] {
    let mut packet = [0u8; PING_PACKET_LEN];
    packet[0] = if is_v6 { 128 } else { 8 };
    packet[4..6].copy_from_slice(&PING_IDENT.to_be_bytes());
    packet[6..8].copy_from_slice(&seq.to_be_bytes());
    packet[ICMP_ECHO_HEADER_LEN..].copy_from_slice(PING_PAYLOAD);
    // The one of ICMPv6 has the addresses in it: the network server fills it, and checks it in the answers.
    let checksum = if is_v6 { 0 } else { internet_checksum(&packet) };
    packet[2..4].copy_from_slice(&checksum.to_be_bytes());
    packet
}

pub fn icmp_echo_reply_matches(packet: &[u8], seq: u16, is_v6: bool) -> bool {
    packet.len() >= ICMP_ECHO_HEADER_LEN
        && packet[0] == if is_v6 { 129 } else { 0 }
        && packet[1] == 0
        && u16::from_be_bytes([packet[4], packet[5]]) == PING_IDENT
        && u16::from_be_bytes([packet[6], packet[7]]) == seq
        && (is_v6 || internet_checksum(packet) == 0)
}

pub fn internet_checksum(bytes: &[u8]) -> u16 {
    let mut sum = 0u32;
    let mut idx = 0usize;
    while idx + 1 < bytes.len() {
        sum = sum.wrapping_add(u16::from_be_bytes([bytes[idx], bytes[idx + 1]]) as u32);
        idx += 2;
    }
    if idx < bytes.len() {
        sum = sum.wrapping_add((bytes[idx] as u32) << 8);
    }
    while sum >> 16 != 0 {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    !(sum as u16)
}

pub fn cmd_tcping(rest: &[u8]) {
    let (host, tail) = next_arg(rest);
    if host.is_empty() {
        write_all(b"tcping: usage: tcping <ip|name> [port]\n");
        return;
    }
    let (port_arg, _) = next_arg(tail);
    let port = if port_arg.is_empty() {
        80
    } else {
        let Some(parsed) = parse_u64(port_arg) else {
            write_all(b"tcping: invalid port\n");
            return;
        };
        if parsed == 0 || parsed > u16::MAX as u64 {
            write_all(b"tcping: invalid port\n");
            return;
        }
        parsed as u16
    };
    let Some(addr) = resolve_host(b"tcping", host, port) else {
        return;
    };

    let mut fd = -1i64;
    let mut attempts = 0usize;
    while attempts < 3 {
        fd = unsafe { syscall::syscall3(syscall::SYS_SOCKET, domain_of(addr), SOCK_STREAM, 0) };
        if fd >= 0 {
            break;
        }
        if sleep_ms_interruptible(50) {
            write_all(b"^C\n");
            return;
        }
        attempts += 1;
    }
    if fd < 0 {
        print_errno(b"tcping socket", fd);
        return;
    }

    let sockaddr = sockaddr(addr, port);
    let Some(start) = monotonic_ns() else {
        write_all(b"tcping: clock unavailable\n");
        let _ = close_fd(fd);
        return;
    };
    let rc = unsafe {
        syscall::syscall3(
            syscall::SYS_CONNECT,
            fd as u64,
            sockaddr.as_ptr() as u64,
            sockaddr.len() as u64,
        )
    };
    let elapsed = monotonic_ns().unwrap_or(start).saturating_sub(start);
    if rc < 0 {
        write_all(b"tcping ");
        write_display(SocketAddr::new(addr, port));
        write_all(b" failed after ");
        write_u64(elapsed / 1_000);
        write_all(b"us");
        print_errno(b" connect", rc);
        let _ = close_fd(fd);
        return;
    }

    write_all(b"tcping ");
    write_display(SocketAddr::new(addr, port));
    write_all(b" connected time=");
    write_u64(elapsed / 1_000);
    write_all(b"us\n");

    let _ = close_fd(fd);
}


fn open_connection(cmd: &[u8], addr: IpAddr, port: u16) -> Option<i64> {
    // SAFETY: no pointer.
    let fd = unsafe { syscall::syscall3(syscall::SYS_SOCKET, domain_of(addr), SOCK_STREAM, 0) };
    if fd < 0 {
        write_all(cmd);
        print_errno(b" socket", fd);
        return None;
    }
    let peer = sockaddr(addr, port);
    // SAFETY: `peer` is a valid address of this length.
    let rc = unsafe { syscall::syscall3(syscall::SYS_CONNECT, fd as u64, peer.as_ptr() as u64, peer.len() as u64) };
    if rc < 0 {
        let _ = close_fd(fd);
        write_all(cmd);
        print_errno(b" connect", rc);
        return None;
    }
    Some(fd)
}

/// Measures a connection: receives until the other side ends, or sends the given number of MiB. `check` receives by
/// one or several connections in turn, and says the Adler-32 sum of what each one gave.
pub fn cmd_netrate(rest: &[u8]) {
    let (host, tail) = next_arg(rest);
    let (port_arg, tail) = next_arg(tail);
    let (what, tail) = next_arg(tail);
    let (connections, _) = next_arg(tail);
    let port = parse_u64(port_arg).and_then(|port| u16::try_from(port).ok()).unwrap_or(0);
    if host.is_empty() || port == 0 {
        write_all(b"netrate: usage: netrate <ip|name> <port> [MiB to send | check [connections]]\n");
        return;
    }
    let Some(addr) = resolve_host(b"netrate", host, port) else { return };
    if what == b"check" {
        return check_streams(addr, port, parse_u64(connections).unwrap_or(1).clamp(1, 60) as usize);
    }
    let Some(fd) = open_connection(b"netrate", addr, port) else { return };
    let start = monotonic_ns().unwrap_or(0);
    let mut buffer = std::vec![0u8; 64 * 1024];
    let wanted = parse_u64(what).map_or(u64::MAX, |mib| mib << 20);
    let (call, sending) = if what.is_empty() { (syscall::SYS_READ, false) } else { (syscall::SYS_WRITE, true) };
    let mut done = 0u64;
    let end = loop {
        let step = (wanted - done).min(buffer.len() as u64);
        if step == 0 {
            break 0;
        }
        // SAFETY: `buffer` holds `step` bytes.
        let rc = unsafe { syscall::syscall3(call, fd as u64, buffer.as_mut_ptr() as u64, step) };
        if rc <= 0 {
            break rc;
        }
        done += rc as u64;
        if check_interrupt_poll() {
            break 0;
        }
    };
    let us = (monotonic_ns().unwrap_or(start).saturating_sub(start) / 1000).max(1);
    let _ = close_fd(fd);
    if end < 0 {
        print_errno(b"netrate", end);
    }
    write_all(if sending { b"sent " } else { b"received " });
    write_u64(done);
    write_all(b" bytes in ");
    write_u64(us / 1000);
    write_all(b" ms: ");
    write_u64(done.saturating_mul(1_000_000) / us / 1024);
    write_all(b" KiB/s\n");
}

fn check_streams(addr: IpAddr, port: u16, connections: usize) {
    struct Stream {
        fd: i64,
        size: u64,
        sum: (u32, u32),
        is_open: bool,
    }
    let mut streams = std::vec::Vec::new();
    for _ in 0..connections {
        let Some(fd) = open_connection(b"netrate", addr, port) else { break };
        streams.push(Stream { fd, size: 0, sum: (1, 0), is_open: true });
    }
    let mut buffer = std::vec![0u8; 64 * 1024];
    while streams.iter().any(|stream| stream.is_open) && !check_interrupt_poll() {
        for stream in streams.iter_mut().filter(|stream| stream.is_open) {
            // SAFETY: `buffer` holds as many bytes.
            let got = unsafe { syscall::syscall3(syscall::SYS_READ, stream.fd as u64, buffer.as_mut_ptr() as u64, buffer.len() as u64) };
            if got <= 0 {
                stream.is_open = false;
                if got < 0 {
                    print_errno(b"netrate", got);
                }
                continue;
            }
            stream.size += got as u64;
            // Short enough for the sums to fit in 32 bits.
            for piece in buffer[..got as usize].chunks(4096) {
                for &byte in piece {
                    stream.sum.0 += u32::from(byte);
                    stream.sum.1 += stream.sum.0;
                }
                stream.sum = (stream.sum.0 % 65521, stream.sum.1 % 65521);
            }
        }
    }
    for stream in streams {
        let _ = close_fd(stream.fd);
        write_all(std::format!("checked {} bytes, sum {:08x}\n", stream.size, stream.sum.1 << 16 | stream.sum.0).as_bytes());
    }
}

/// Resolves `name` through the network policy Arbiter (`SYS_NET_RESOLVE`,
/// network/TLS plan phase 4). The returned addresses are admitted for this
/// process's next `connect` to `port` (0 = every port the Pact allows).
pub fn net_resolve(name: &[u8], port: u16) -> Result<std::vec::Vec<IpAddr>, i64> {
    const ALL_KINDS: u64 = 1;
    let mut out = [[0u8; 16]; 8];
    // SAFETY: `name` and `out` are valid slices whose lengths are passed with them.
    let rc = unsafe {
        syscall::syscall6(
            syscall::SYS_NET_RESOLVE,
            name.as_ptr() as u64,
            name.len() as u64,
            port as u64,
            out.as_mut_ptr() as u64,
            out.len() as u64,
            ALL_KINDS,
        )
    };
    if rc < 0 {
        Err(rc)
    } else {
        Ok(out.iter().take(rc as usize).map(|ip| Ipv6Addr::from(*ip).to_canonical()).collect())
    }
}

/// An address, or the first one of a name resolved under the caller's Pact.
pub fn resolve_host(cmd: &[u8], host: &[u8], port: u16) -> Option<IpAddr> {
    if let Some(addr) = parse_ip(host) {
        return Some(addr);
    }
    match net_resolve(host, port) {
        Ok(addrs) if !addrs.is_empty() => Some(addrs[0]),
        Ok(_) => {
            write_all(cmd);
            write_all(b": no address\n");
            None
        }
        Err(rc) => {
            write_all(cmd);
            write_all(b": cannot resolve ");
            write_all(host);
            print_errno(b"", rc);
            None
        }
    }
}

/// `resolve <name> [port]`: ask the Arbiter, print the admitted addresses and the time taken.
pub fn cmd_resolve(rest: &[u8]) {
    let (name, tail) = next_arg(rest);
    if name.is_empty() {
        write_all(b"resolve: usage: resolve <name> [port]\n");
        return;
    }
    let (port_arg, _) = next_arg(tail);
    let port = if port_arg.is_empty() {
        0
    } else {
        match parse_u64(port_arg) {
            Some(p) if p > 0 && p <= u16::MAX as u64 => p as u16,
            _ => {
                write_all(b"resolve: invalid port\n");
                return;
            }
        }
    };
    let start = monotonic_ns().unwrap_or(0);
    let result = net_resolve(name, port);
    let elapsed = monotonic_ns().unwrap_or(start).saturating_sub(start);
    match result {
        Ok(addrs) => {
            write_all(b"resolve ");
            write_all(name);
            write_all(b" ->");
            for a in addrs {
                write_all(b" ");
                write_display(a);
            }
            write_all(b" (");
            write_u64(elapsed / 1_000);
            write_all(b"us)\n");
        }
        Err(rc) => {
            write_all(b"resolve ");
            write_all(name);
            write_all(b" failed after ");
            write_u64(elapsed / 1_000);
            write_all(b"us");
            print_errno(b"", rc);
        }
    }
}
