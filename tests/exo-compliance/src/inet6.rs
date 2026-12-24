//! IPv6 inside the machine, beside IPv4, and what programs expect of the addresses and of the pieces of a
//! message whatever their kind.

use crate::raw::*;
use exo_abi::errno::{EADDRINUSE, EAFNOSUPPORT, EMSGSIZE};
use exo_abi::numbers::{SYS_GETSOCKNAME, SYS_READV, SYS_SETSOCKOPT, SYS_WRITEV};
use std::io::{ErrorKind, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, TcpStream, ToSocketAddrs, UdpSocket};
use std::os::fd::{AsRawFd, FromRawFd};
use std::time::Duration;

const AF_INET6: u16 = 10;
const V4: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);
const V6: IpAddr = IpAddr::V6(Ipv6Addr::LOCALHOST);
const LIMIT: Option<Duration> = Some(Duration::from_secs(5));

fn text(error: std::io::Error) -> String {
    format!("{error} ({:?})", error.raw_os_error())
}

fn same<T: PartialEq + std::fmt::Debug>(what: &str, got: T, expected: T) -> Result<(), String> {
    if got == expected { Ok(()) } else { Err(format!("{what}: {got:?} instead of {expected:?}")) }
}

/// `sockaddr_in6`, with more behind it: nothing may be written there.
#[repr(C)]
struct Address {
    bytes: [u8; 28],
    behind: [u8; 12],
}

impl Address {
    fn empty() -> Self {
        Self { bytes: [0xAA; 28], behind: [0xAA; 12] }
    }

    fn of(ip: Ipv6Addr, port: u16) -> Self {
        let mut address = Self { bytes: [0; 28], behind: [0; 12] };
        address.bytes[..2].copy_from_slice(&AF_INET6.to_ne_bytes());
        address.bytes[2..4].copy_from_slice(&port.to_be_bytes());
        address.bytes[8..24].copy_from_slice(&ip.octets());
        address
    }

    fn at(&self) -> u64 {
        &raw const *self as u64
    }
}

fn call(number: u64, args: [u64; 6]) -> i64 {
    let [a, b, c, d, e, f] = args;
    // SAFETY: every caller gives addresses of values that live through the call, with their sizes.
    unsafe { syscall6(number, a, b, c, d, e, f) }
}

/// Sends a byte each way.
fn speak(mut one: TcpStream, other: &TcpListener) -> Result<SocketAddr, String> {
    let (mut two, peer) = other.accept().map_err(text)?;
    let mut byte = [0];
    one.write_all(b"?").and_then(|()| two.read_exact(&mut byte)).map_err(text)?;
    same("asked", byte, *b"?")?;
    two.write_all(b"!").and_then(|()| one.read_exact(&mut byte)).map_err(text)?;
    same("answered", byte, *b"!")?;
    Ok(peer)
}

fn connections() -> Result<(), String> {
    let mapped = Ipv4Addr::LOCALHOST.to_ipv6_mapped();
    let listener = TcpListener::bind((V6, 0)).map_err(text)?;
    let port = listener.local_addr().map_err(text)?.port();
    let near = TcpStream::connect((V6, port)).map_err(text)?;
    same("own address", (near.local_addr().map_err(text)?.ip(), near.peer_addr().map_err(text)?), (V6, (V6, port).into()))?;
    same("peer", speak(near, &listener)?.ip(), V6)?;
    same("peer of nobody", speak(TcpStream::connect((Ipv6Addr::UNSPECIFIED, port)).map_err(text)?, &listener)?.ip(), V6)?;
    let refused = |address: (IpAddr, u16)| TcpStream::connect(address).map(drop).map_err(|error| error.kind());
    same("IPv4 to an IPv6 place", refused((V4, port)), Err(ErrorKind::ConnectionRefused))?;
    // The same port is free for IPv4, also when it is written as an IPv6 address.
    let other = TcpListener::bind((mapped, port)).map_err(text)?;
    same("peer by IPv4", speak(TcpStream::connect((V4, port)).map_err(text)?, &other)?.ip(), mapped.into())?;
    same("peer by IPv4 in disguise", speak(TcpStream::connect((mapped, port)).map_err(text)?, &other)?.ip(), mapped.into())?;
    match TcpListener::bind((V4, port)) {
        Err(error) if error.raw_os_error() == Some(-EADDRINUSE as i32) => Ok(()),
        other => Err(format!("the port was taken twice: {other:?}")),
    }
}

/// A place of nobody in particular hears both kinds, unless it says that it does not want to.
fn both_kinds() -> Result<(), String> {
    let place = |only_v6: bool, port: u16| {
        let fd = call(SYS_SOCKET, [AF_INET6.into(), 2, 0, 0, 0, 0]);
        let (only, here) = (i32::from(only_v6), Address::of(Ipv6Addr::UNSPECIFIED, port));
        same("IPV6_V6ONLY", call(SYS_SETSOCKOPT, [fd as u64, 41, 26, &raw const only as u64, 4, 0]), 0)?;
        same("bind", call(SYS_BIND, [fd as u64, here.at(), 28, 0, 0, 0]), 0)?;
        // SAFETY: the socket was made above, and nothing else owns it.
        let socket = unsafe { UdpSocket::from_raw_fd(fd as i32) };
        socket.set_read_timeout(LIMIT).map_err(text)?;
        Ok::<_, String>((socket.local_addr().map_err(text)?.port(), socket))
    };
    let mut data = [0; 8];
    let (port, both) = place(false, 0)?;
    let taken = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, port)).map(drop).map_err(|error| error.raw_os_error());
    same("the port for IPv4 too", taken, Err(Some(-EADDRINUSE as i32)))?;
    for (ip, seen_as) in [(V4, Ipv4Addr::LOCALHOST.to_ipv6_mapped().into()), (V6, V6)] {
        let one = UdpSocket::bind((ip, 0)).map_err(text)?;
        one.send_to(b"hello", (ip, port)).map_err(text)?;
        let (size, from) = both.recv_from(&mut data).map_err(text)?;
        same("heard", (&data[..size], from.ip()), (&b"hello"[..], seen_as))?;
        // And it can answer.
        one.set_read_timeout(LIMIT).map_err(text)?;
        both.send_to(b"you too", from).map_err(text)?;
        same("the answer", one.recv(&mut data).map_err(text)?, 7)?;
    }
    drop(both);

    let (port, only_v6) = place(true, 0)?;
    let only_v4 = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, port)).map_err(text)?;
    only_v4.set_read_timeout(LIMIT).map_err(text)?;
    for (ip, place) in [(V4, &only_v4), (V6, &only_v6)] {
        let one = UdpSocket::bind((ip, 0)).map_err(text)?;
        one.send_to(b"hello", (ip, port)).map_err(text)?;
        same("the right one hears", place.recv_from(&mut data).map_err(text)?.1.ip(), ip)?;
    }
    Ok(())
}

fn datagrams() -> Result<(), String> {
    let place = |ip: IpAddr| UdpSocket::bind((ip, 0)).and_then(|socket| socket.set_read_timeout(LIMIT).map(|()| socket)).map_err(text);
    for ip in [V4, V6] {
        let (one, two, stranger) = (place(ip)?, place(ip)?, place(ip)?);
        let (here, there) = (one.local_addr().map_err(text)?, two.local_addr().map_err(text)?);
        one.connect(there).map_err(text)?;
        // Only the one that it has chosen may speak to a connected socket.
        stranger.send_to(b"trust me", here).map_err(text)?;
        two.send_to(b"it is me", here).map_err(text)?;
        let mut data = [0; 64];
        let size = one.recv(&mut data).map_err(text)?;
        same("a stranger was heard", &data[..size], b"it is me")?;

        // Three pieces make one packet, also when they are received.
        let parts = [&b"one "[..], b"", b"two ", b"three"].map(|part| Iovec { iov_base: part.as_ptr() as u64, iov_len: part.len() as u64 });
        let message = Msghdr { msg_iov: parts.as_ptr() as u64, msg_iovlen: 4, ..Msghdr::default() };
        let fd = one.as_raw_fd() as u64;
        same("sendmsg", call(SYS_SENDMSG, [fd, &raw const message as u64, 0, 0, 0, 0]), 13)?;
        same("writev", call(SYS_WRITEV, [fd, parts.as_ptr() as u64, 4, 0, 0, 0]), 13)?;
        let (size, from) = two.recv_from(&mut data).map_err(text)?;
        same("sendmsg: the packet", (&data[..size], from), (&b"one two three"[..], here))?;
        let (mut first, mut second) = ([0u8; 5], [0u8; 30]);
        let places = [Iovec { iov_base: first.as_mut_ptr() as u64, iov_len: 5 }, Iovec { iov_base: second.as_mut_ptr() as u64, iov_len: 30 }];
        same("readv", call(SYS_READV, [two.as_raw_fd() as u64, places.as_ptr() as u64, 2, 0, 0, 0]), 13)?;
        same("readv: the packet", (&first, &second[..8]), (b"one t", &b"wo three"[..]))?;

        // What does not fit is lost, and the next packet is whole.
        two.send_to(b"a long one", here).and_then(|_| two.send_to(b"next", here)).map_err(text)?;
        same("cut", one.recv(&mut data[..4]).map_err(text)?, 4)?;
        let size = one.recv(&mut data).map_err(text)?;
        same("after a cut", &data[..size], b"next")?;
        let too_large = one.send(&vec![0; 70_000]).map_err(|error| error.raw_os_error());
        same("70 000 bytes", too_large, Err(Some(-EMSGSIZE as i32)))?;
    }
    Ok(())
}

/// The kernel never writes more than the program has room for, and says how much there was to write.
fn addresses() -> Result<(), String> {
    let (one, two) = (UdpSocket::bind((V6, 0)).map_err(text)?, UdpSocket::bind((V6, 0)).map_err(text)?);
    let here = one.local_addr().map_err(text)?;
    let whole = Address::of(Ipv6Addr::LOCALHOST, two.local_addr().map_err(text)?.port());
    let fd = one.as_raw_fd() as u64;
    for room in [0u32, 7, 16, 28, 40] {
        two.send_to(b"x", here).map_err(text)?;
        let (mut from, mut size, mut byte) = (Address::empty(), room, 0u8);
        let got = call(SYS_RECVFROM, [fd, &raw mut byte as u64, 1, 0, &raw mut from as u64, &raw mut size as u64]);
        let written = (room as usize).min(28);
        same("recvfrom", (got, size, byte), (1, 28, b'x'))?;
        same("the address", &from.bytes[..written], &whole.bytes[..written])?;
        same("behind the address", (from.bytes[written..].iter().all(|&byte| byte == 0xAA), from.behind), (true, [0xAA; 12]))?;
        let (mut own, mut size) = (Address::empty(), room);
        same("getsockname", (call(SYS_GETSOCKNAME, [fd, &raw mut own as u64, &raw mut size as u64, 0, 0, 0]), size), (0, 28))?;
        same("behind getsockname", own.bytes[written..].iter().all(|&byte| byte == 0xAA), true)?;
    }
    let v4 = UdpSocket::bind((V4, 0)).map_err(text)?;
    let sent = |fd: u64, size: u64| call(SYS_SENDTO, [fd, b"x".as_ptr() as u64, 1, 0, whole.at(), size]);
    same("IPv6 for an IPv4 socket", sent(v4.as_raw_fd() as u64, 28), EAFNOSUPPORT)?;
    same("an address cut short", sent(fd, 20), EINVAL)
}

fn names() -> Result<(), String> {
    let found = |name: &str| (name, 80).to_socket_addrs().map(|found| found.map(|address| address.ip()).collect::<Vec<_>>()).map_err(text);
    same("localhost", found("localhost")?, vec![V4, V6])?;
    same("::1", found("::1")?, vec![V6])?;
    same("[::1]:80", "[::1]:80".to_socket_addrs().map_err(text)?.collect(), vec![SocketAddr::from((V6, 80))])
}

pub fn t5_inet6() -> Result<(), String> {
    connections().map_err(|why| format!("connections: {why}"))?;
    both_kinds().map_err(|why| format!("both kinds: {why}"))?;
    datagrams().map_err(|why| format!("datagrams: {why}"))?;
    addresses().map_err(|why| format!("addresses: {why}"))?;
    names().map_err(|why| format!("names: {why}"))
}
